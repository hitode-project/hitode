use std::ptr::null_mut;
use std::time::{Duration, Instant};

use adv_cpu_core::memory::{EXEC, PAGE_SIZE, READ, SHARED, WRITE};

use super::{BASE, CODE, CpuState, DATA, Executor, LEN, Memory, Rng, RunOutcome, STACK};
use super::{BlockEncoderOptions, alu_imm};
use crate::native::{Checks, Run};
use crate::runtime::Exit;
use iced_x86::code_asm::*;

const HOST_PAGE: usize = 0x4000;
const SPECIAL: u32 = 0x2_0000;
const OUTPUT: u32 = DATA + 0x1000;
const RESULTS: u32 = DATA + 0x3000;
const FRAME: u32 = STACK + 0x2000;

struct Image {
    code: Vec<u8>,
    head: u32,
    stop: u32,
    end: u32,
}

impl Image {
    fn loop_body(build: impl FnOnce(&mut CodeAssembler, CodeLabel, CodeLabel)) -> Self {
        Self::assemble(build, |_| {})
    }

    fn assemble(
        build: impl FnOnce(&mut CodeAssembler, CodeLabel, CodeLabel),
        finish: impl FnOnce(&mut CodeAssembler),
    ) -> Self {
        Self::with_prelude(|a, _| a.nop().unwrap(), build, finish)
    }

    fn with_prelude(
        prelude: impl FnOnce(&mut CodeAssembler, CodeLabel),
        build: impl FnOnce(&mut CodeAssembler, CodeLabel, CodeLabel),
        finish: impl FnOnce(&mut CodeAssembler),
    ) -> Self {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        let mut stop = a.create_label();
        // Start outside the loop so the form is reached from Tier 1.
        prelude(&mut a, stop);
        a.set_label(&mut head).unwrap();
        build(&mut a, head, stop);
        a.set_label(&mut stop).unwrap();
        finish(&mut a);
        a.int3().unwrap();
        let result = a
            .assemble_options(
                u64::from(CODE),
                BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
            )
            .unwrap();
        Self {
            head: result.label_ip(&head).unwrap() as u32,
            stop: result.label_ip(&stop).unwrap() as u32,
            end: CODE + result.inner.code_buffer.len() as u32 - 1,
            code: result.inner.code_buffer,
        }
    }
}

fn latch(a: &mut CodeAssembler, head: CodeLabel) {
    a.dec(ecx).unwrap();
    a.jne(head).unwrap();
}

fn initial(count: u32) -> CpuState {
    CpuState {
        eip: CODE,
        regs: [0, count, 0, 0, FRAME, 0, DATA, OUTPUT],
        ..CpuState::default()
    }
}

// spec: A64-OPT-9, A64-OPT-13
#[test]
fn resident_word_comparison_keeps_both_halves_of_a_spilled_byte_mask() {
    let image = Image::loop_body(|a, head, _| {
        a.movdqu(xmm0, xmmword_ptr(esi)).unwrap();
        a.pcmpeqw(xmm0, xmm1).unwrap();
        a.pmovmskb(eax, xmm0).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        // Keep more frequently used words live than the resident GP registers.
        for i in 0..18 {
            let word = dword_ptr(esp + i * 4);
            a.xor(edx, word).unwrap();
            a.add(ebx, word).unwrap();
            a.sub(ebp, word).unwrap();
        }
        a.add(esi, 16).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
    });
    let mut trial = Trial::new(&image, &initial(8), "UTF-16 mismatches", &[], |m| {
        for lane in 0..8 {
            m.write(DATA + 16 * lane + 2 * lane, &1u16.to_le_bytes())
                .unwrap();
        }
    });
    trial.live.native.as_mut().unwrap().count_resident_entries = true;
    trial.install();
    assert_eq!(trial.compare(1024).0, RunOutcome::ReachedStop);
    assert!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .diagnostics
            .resident_entries
            > 0
    );
}

// spec: A64-OPT-2, A64-OPT-9
#[test]
fn resident_reads_esp_after_a_push_with_a_known_stack_pointer() {
    let image = Image::loop_body(|a, head, _| {
        a.mov(esp, FRAME).unwrap();
        a.push(edx).unwrap();
        a.mov(eax, esp).unwrap();
        a.pop(edx).unwrap();
        latch(a, head);
    });
    let state = initial(8);
    let mut trial = Trial::new(&image, &state, "known ESP after push", &[], |_| {});
    trial.install();
    assert_eq!(trial.compare(128).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.state.regs[0], FRAME - 4);
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn resident_reloads_a_saved_frame_pointer_after_a_control_word_store() {
    let image = Image::loop_body(|a, head, _| {
        a.push(esp).unwrap();
        a.fnstcw(word_ptr(esp)).unwrap();
        a.pop(ebp).unwrap();
        a.mov(eax, dword_ptr(ebp)).unwrap();
        a.mov(ebp, esp).unwrap();
        latch(a, head);
    });
    let mut state = initial(8);
    state.regs[5] = FRAME;
    state.x87.status |= 0x20;
    let restored = (FRAME & 0xffff_0000) | u32::from(state.x87.control);
    let mut trial = Trial::new(&image, &state, "modified saved frame pointer", &[], |m| {
        m.map(restored & !0x3fff, HOST_PAGE, READ | WRITE).unwrap();
        m.write(restored, &42u32.to_le_bytes()).unwrap();
        m.write(FRAME, &17u32.to_le_bytes()).unwrap();
    });
    assert!(trial.try_install_at(state));
    assert_eq!(trial.compare(128).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.state.regs[0], 42);
}

// spec: A64A-FALL-4 A64-OPT-4 A64-OPT-9
#[test]
fn resident_delivers_pending_x87_exception_at_the_waiting_instruction() {
    for integer_load in [false, true] {
        let image = Image::loop_body(|a, head, _| {
            let mut latch_label = a.create_label();
            a.fnstcw(word_ptr(edi + 8)).unwrap();
            a.test(ebx, ebx).unwrap();
            a.jz(latch_label).unwrap();
            if integer_load {
                a.fild(qword_ptr(esi)).unwrap();
            } else {
                a.fld1().unwrap();
            }
            a.fstp(qword_ptr(edi)).unwrap();
            a.set_label(&mut latch_label).unwrap();
            latch(a, head);
        });
        for (pending, take_waiting) in [(true, true), (true, false), (false, true)] {
            let mut state = initial(3);
            state.regs[3] = u32::from(take_waiting);
            state.x87.status = if pending { 0x80a1 } else { 0x20 };
            state.x87.control = 0x027e;
            if !pending {
                // The successful arm pushes and pops 1.0 in the empty slot.
                state.x87.regs[7] = adv_cpu_core::X87Register::from_parts(1 << 63, 0x3fff);
            }
            let mut trial = Trial::new(&image, &state, "x87 exception boundary", &[], |memory| {
                memory.write(DATA, &1u64.to_le_bytes()).unwrap();
            });
            trial.live.native.as_mut().unwrap().count_resident_entries = true;
            let mut nomination = state;
            nomination.regs[3] = 0;
            assert!(trial.try_install_at(nomination));

            let serial = trial.reference.run(trial.stop, 128).unwrap();
            if pending && take_waiting {
                assert!(matches!(serial, RunOutcome::Trap { vector: 16, .. }));
            } else {
                assert_eq!(serial, RunOutcome::ReachedStop);
            }
            assert_eq!(trial.live.run(trial.stop, 128).unwrap(), serial);
            trial.same_state();
            trial.same_position_and_memory(0, false);
            let diag = &trial.live.native.as_ref().unwrap().diagnostics;
            assert_eq!(diag.resident_entries, 1);
        }
    }
}

// spec: A64-OPT-6 A64-OPT-9
#[test]
fn resident_x87_exits_empty_popped_slots_without_changing_their_bytes() {
    let image = Image::loop_body(|a, head, stop| {
        a.fstp(qword_ptr(edi)).unwrap();
        a.div(esi).unwrap();
        a.dec(ecx).unwrap();
        a.jz(stop).unwrap();
        a.fld(qword_ptr(edi)).unwrap();
        a.jmp(head).unwrap();
    });
    for cold in [false, true] {
        let mut state = initial(3);
        state.regs[6] = u32::from(!cold);
        state.x87.push(adv_cpu_core::X87Register::default());
        let raw = adv_cpu_core::X87Register::from_parts(1 << 63, 0x3fff);
        state.x87.push(raw);
        state.x87.status |= 0x20;
        let popped = state.x87.top();
        let mut trial = Trial::new(&image, &state, "x87 stack pop", &[], |_| {});
        trial.live.native.as_mut().unwrap().count_resident_entries = true;
        assert!(trial.try_install_at(state));

        let first = trial.run_native(128).unwrap();
        assert_eq!(first.exit, Exit::Dispatch);
        assert_eq!(first.retired, if cold { 2 } else { 17 });
        let retired = u64::from(first.retired);
        trial.reference.run(trial.stop, retired).unwrap();
        trial.same_position_and_memory(retired, !cold);
        trial.same_state();
        assert_eq!(trial.live.state.x87.physical_tag(popped), 3);
        assert_eq!(trial.live.state.x87.regs[popped], raw);

        let diag = &trial.live.native.as_ref().unwrap().diagnostics;
        assert_eq!(diag.resident_entries, 1);
        assert_eq!(diag.resident_cold_exits, u64::from(cold));
    }
}

// spec: A64-OPT-4 A64-OPT-6
#[test]
fn resident_x87_form_passes_arrival_status_bits_through() {
    // fnstsw reads the arrival's C0, C2, C3 and sticky exceptions.
    let image = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fadd(qword_ptr(esi + 8)).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fnstsw(word_ptr(edi + 8)).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    let mut state = initial(4);
    state.x87.control = 0x027f;
    state.x87.status = 0x20;
    let mut trial = Trial::new(&image, &state, "x87 status pass-through", &[], |m| {
        for i in 0..8u32 {
            m.write(DATA + i * 8, &(f64::from(i) * 1.5 + 0.25).to_le_bytes())
                .unwrap();
        }
    });
    trial.live.native.as_mut().unwrap().count_resident_entries = true;
    assert!(trial.try_install_at(state.clone()));
    // C3, C2, C1, C0, ZE and IE differ from the nomination.
    for cpu in [&mut trial.live.state, &mut trial.reference.state] {
        cpu.x87.status = 0x20 | 0x4500 | 0x200 | 0x4 | 0x1;
    }
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let diag = &trial.live.native.as_ref().unwrap().diagnostics;
    assert!(diag.resident_entries > 0);
}

struct Trial<'a> {
    live: Executor,
    reference: Executor,
    stop: u32,
    end: u32,
    head: u32,
    extra_memory: &'a [(u32, usize)],
    context: String,
}

impl<'a> Trial<'a> {
    fn new(
        image: &Image,
        state: &CpuState,
        context: impl Into<String>,
        extra_memory: &'a [(u32, usize)],
        setup: impl Fn(&mut Memory),
    ) -> Self {
        Self::new_window(BASE, LEN, image, state, context, extra_memory, setup)
    }

    fn new_window(
        base: u32,
        len: usize,
        image: &Image,
        state: &CpuState,
        context: impl Into<String>,
        extra_memory: &'a [(u32, usize)],
        setup: impl Fn(&mut Memory),
    ) -> Self {
        let make = |translated| {
            let mut memory = Memory::window_at_host_size(base, len, HOST_PAGE).unwrap();
            memory.map(CODE, HOST_PAGE, READ | WRITE).unwrap();
            memory.write(CODE, &image.code).unwrap();
            memory.protect(CODE, HOST_PAGE, READ | EXEC).unwrap();
            memory.map(DATA, HOST_PAGE, READ | WRITE).unwrap();
            memory.map(STACK, HOST_PAGE, READ | WRITE).unwrap();
            setup(&mut memory);
            let mut cpu = Executor::create(memory, translated).unwrap();
            cpu.state = state.clone();
            if let Some(native) = &mut cpu.native {
                native.first_visits = false;
                native.promotion = 0;
            }
            cpu
        };
        Self {
            live: make(true),
            reference: make(false),
            stop: image.stop,
            end: image.end,
            head: image.head,
            extra_memory,
            context: context.into(),
        }
    }

    fn try_install(&mut self) -> bool {
        self.try_install_at(CpuState::default())
    }

    fn try_install_at(&mut self, mut at: CpuState) -> bool {
        let native = self.live.native.as_mut().unwrap();
        let memory = &mut self.live.memory;
        memory.attach().unwrap();
        // Register the stop before installing the form. New stops can cut units.
        native
            .run(&mut self.live.state, memory, self.stop, 0, null_mut())
            .unwrap();
        at.eip = self.head;
        native.force_resident_at(memory, at)
    }

    fn install(&mut self) {
        assert!(
            self.try_install(),
            "{}: no resident form at {:#x}",
            self.context,
            self.head,
        );
    }

    fn same_state(&self) {
        let mut live = self.live.state.clone();
        let mut reference = self.reference.state.clone();
        for cpu in [&mut live, &mut reference] {
            cpu.settle_flags();
            cpu.refresh_mmx();
        }
        let context = &self.context;
        assert_eq!(
            live.regs, reference.regs,
            "{context}: GPRs at {:#x}",
            live.eip
        );
        assert_eq!(
            live.eflags, reference.eflags,
            "{context}: EFLAGS at {:#x}",
            live.eip
        );
        assert_eq!(live.x87, reference.x87, "{context}: x87 at {:#x}", live.eip);
        assert_eq!(live.xmm, reference.xmm, "{context}: XMM at {:#x}", live.eip);
        assert_eq!(
            live.mxcsr, reference.mxcsr,
            "{context}: MXCSR at {:#x}",
            live.eip
        );
        assert_eq!(live.mmx, reference.mmx, "{context}: MMX at {:#x}", live.eip);
        assert_eq!(
            live.fault_addr, reference.fault_addr,
            "{context}: fault address"
        );
    }

    fn same_position_and_memory(&self, retired: u64, terminal: bool) {
        let context = &self.context;
        assert_eq!(
            self.live.state.eip, self.reference.state.eip,
            "{context}: EIP after {retired}"
        );
        // Frame cells may be dead at a checkpoint (A64-OPT-3).
        let frame = terminal.then_some((STACK, HOST_PAGE));
        for (addr, len) in [(CODE, HOST_PAGE), (DATA, HOST_PAGE)]
            .into_iter()
            .chain(self.extra_memory.iter().copied())
            .chain(frame)
        {
            let live = self.live.memory.read_data(addr, len).unwrap();
            let reference = self.reference.memory.read_data(addr, len).unwrap();
            assert!(
                live == reference,
                "{context}: memory at {addr:#x} after {retired}"
            );
        }
    }

    fn run_native(&mut self, fuel: u64) -> Option<Run> {
        self.live.memory.attach().unwrap();
        self.live.state.settle_flags();
        self.live
            .native
            .as_mut()
            .unwrap()
            .run(
                &mut self.live.state,
                &mut self.live.memory,
                self.stop,
                fuel,
                null_mut(),
            )
            .unwrap()
    }

    /// Check every return from native code, then compare any instruction the
    /// owner must finish in Tier 0. A wrong retirement count advances the
    /// reference to a different instruction or a different loop iteration.
    /// Dead registers at checkpoints are tested by resuming from both states.
    fn compare(&mut self, fuel: u64) -> (RunOutcome, u64) {
        let mut retired = 0;
        for _ in 0..=fuel {
            let stop = self.stop;
            if self.live.state.eip == stop {
                self.same_state();
                return (RunOutcome::ReachedStop, retired);
            }
            if retired >= fuel {
                return (RunOutcome::Budget, retired);
            }
            if let Some(run) = self.run_native(fuel - retired) {
                let units = u64::from(run.retired);
                let outcome = self.reference.run(stop, units).unwrap();
                assert!(
                    matches!(outcome, RunOutcome::ReachedStop | RunOutcome::Budget),
                    "{}: Tier 0 stopped before the native exit: {outcome:?}",
                    self.context,
                );
                assert_eq!(
                    self.reference.state.fuel, 0,
                    "{}: retired count at stop",
                    self.context
                );
                retired += units;
                self.same_position_and_memory(retired, self.live.state.eip == stop);
                match run.exit {
                    Exit::Dispatch | Exit::Budget => continue,
                    Exit::Event(crate::runtime::Event::Replay | crate::runtime::Event::Fetch)
                        if retired >= fuel =>
                    {
                        continue;
                    }
                    Exit::Event(crate::runtime::Event::Replay | crate::runtime::Event::Fetch) => {}
                    exit => panic!("{}: unexpected native exit {exit:?}", self.context),
                }
            }
            let outcome = self.live.run_interpreted(stop, 1).unwrap();
            let expected = self.reference.run(stop, 1).unwrap();
            assert_eq!(outcome, expected, "{}: Tier-0 completion", self.context);
            assert_eq!(
                self.live.state.fuel, self.reference.state.fuel,
                "{}: Tier-0 retired count",
                self.context
            );
            retired += 1 - self.live.state.fuel;
            self.same_position_and_memory(retired, outcome != RunOutcome::Budget);
            if outcome != RunOutcome::Budget {
                self.same_state();
                return (outcome, retired);
            }
        }
        panic!("{}: too many returns to the owner", self.context);
    }

    fn compare_epilogue(&mut self) {
        const FUEL: u64 = 64;
        for cpu in [&mut self.live, &mut self.reference] {
            assert_eq!(cpu.run(self.end, FUEL).unwrap(), RunOutcome::ReachedStop);
        }
        assert_eq!(
            self.live.state.fuel, self.reference.state.fuel,
            "{}: epilogue retired count",
            self.context
        );
        self.same_position_and_memory(FUEL - self.live.state.fuel, true);
        self.same_state();
    }
}

#[derive(Clone, Copy, Debug)]
enum InnerRole {
    ShiftCount,
    WordIndex,
}

fn nested_frame_loop(role: InnerRole, frame_offset: i32, locals: i32) -> Image {
    Image::with_prelude(
        |a, stop| {
            a.lea(ebp, esp + frame_offset).unwrap();
            a.mov(edx, dword_ptr(ebp - 8)).unwrap();
            a.xor(edi, edi).unwrap();
            a.test(edx, edx).unwrap();
            a.jle(stop).unwrap();
            a.mov(esi, dword_ptr(ebp - 12)).unwrap();
            a.mov(ecx, dword_ptr(ebp - 4)).unwrap();
        },
        |a, head, stop| {
            let mut inner = a.create_label();
            let mut reload = a.create_label();
            let mut join = a.create_label();
            a.mov(dl, byte_ptr(edi + ecx)).unwrap();
            a.xor(eax, eax).unwrap();
            a.xor(ecx, ecx).unwrap();
            a.movsx(ebx, dl).unwrap();
            a.test(dl, dl).unwrap();
            a.jle(reload).unwrap();
            a.set_label(&mut inner).unwrap();
            let word = match role {
                InnerRole::ShiftCount => dword_ptr(esi),
                InnerRole::WordIndex => dword_ptr(esi + ecx * 4),
            };
            a.mov(edx, word).unwrap();
            for local in 0..locals {
                a.xor(eax, dword_ptr(ebp + 32 + 4 * local)).unwrap();
            }
            a.add(eax, eax).unwrap();
            if matches!(role, InnerRole::ShiftCount) {
                a.shr(edx, cl).unwrap();
            }
            a.inc(ecx).unwrap();
            a.and(edx, 1).unwrap();
            a.or(eax, edx).unwrap();
            a.cmp(ecx, ebx).unwrap();
            a.jl(inner).unwrap();
            a.mov(ecx, dword_ptr(ebp - 4)).unwrap();
            a.mov(dl, byte_ptr(edi + ecx)).unwrap();
            a.jmp(join).unwrap();
            a.set_label(&mut reload).unwrap();
            a.mov(ecx, dword_ptr(ebp - 4)).unwrap();
            a.set_label(&mut join).unwrap();
            a.cmp(dword_ptr(ebp + 8), 0).unwrap();
            a.je(stop).unwrap();
            a.inc(edi).unwrap();
            a.cmp(edi, dword_ptr(ebp - 8)).unwrap();
            a.jl(head).unwrap();
        },
        observe_registers,
    )
}

fn nested_frame_trial(
    role: InnerRole,
    frame_offset: i32,
    table: &[u8],
    word: u32,
    soft_word: bool,
    context: impl Into<String>,
) -> Trial<'static> {
    // Keep more values live across the checked load than fit in registers.
    let locals = if soft_word { 18 } else { 0 };
    let image = nested_frame_loop(role, frame_offset, locals);
    let extra: &[_] = if soft_word {
        &[(SPECIAL, PAGE_SIZE)]
    } else {
        &[]
    };
    let mut trial = Trial::new(&image, &initial(0), context, extra, |m| {
        m.write(DATA, table).unwrap();
        let word_addr = if soft_word {
            soft_page(m, word);
            SPECIAL
        } else {
            let words: Vec<_> = (0..32)
                .flat_map(|i| word.rotate_left(i).to_le_bytes())
                .collect();
            m.write(DATA + 0x800, &words).unwrap();
            DATA + 0x800
        };
        let frame = FRAME + frame_offset as u32;
        for local in 0..locals as u32 {
            m.write(
                frame + 32 + 4 * local,
                &word.rotate_left(local).to_le_bytes(),
            )
            .unwrap();
        }
        for (offset, value) in [
            (-12, word_addr),
            (-8, table.len() as u32),
            (-4, DATA),
            (8, 1),
        ] {
            m.write(frame.wrapping_add_signed(offset), &value.to_le_bytes())
                .unwrap();
        }
    });
    if soft_word {
        trial.live.native.as_mut().unwrap().checks = Checks::All;
    }
    trial
}

fn enter_nested_loop(trial: &mut Trial<'_>, force: bool) {
    let initial = trial.live.state.clone();
    if force {
        assert_eq!(
            trial.reference.run(trial.head, 64).unwrap(),
            RunOutcome::ReachedStop
        );
        trial.live.memory.attach().unwrap();
        trial.run_native(0);
        assert!(
            trial
                .live
                .native
                .as_mut()
                .unwrap()
                .force_resident_at(&mut trial.live.memory, trial.reference.state.clone(),)
        );
    } else {
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        assert!(native.unit_address(trial.head).is_none());
        assert_eq!(native.resident_arrivals(trial.head), Some(0));
    }
    trial.live.state = initial.clone();
    trial.reference.state = initial;
}

// spec: A64-OPT-7, A64-OPT-8, A64-OPT-9
#[test]
fn nested_loop_reloads_the_table_base_at_the_outer_head() {
    let table: Vec<u8> = [3, 0, 1, 0xff, 5].into_iter().cycle().take(96).collect();
    for (force, soft_word) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut trial = nested_frame_trial(
            InnerRole::ShiftCount,
            16,
            &table,
            0x1234_567d,
            soft_word,
            format!("nested frame loop force {force} soft word {soft_word}"),
        );
        enter_nested_loop(&mut trial, force);
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .resident_arrivals(trial.head)
                .unwrap()
                > 0
        );
        trial.compare_epilogue();
    }
}

// spec: A64-OPT-9
#[test]
fn seeded_nested_loops_reload_registers_reused_in_inner_loops() {
    for role in [InnerRole::ShiftCount, InnerRole::WordIndex] {
        for seed in SEEDS {
            let mut rng = Rng(seed);
            let frame_offset = 4 * rng.below(9) as i32;
            let table: Vec<_> = (0..24)
                .map(|_| (rng.below(12) as u8).wrapping_sub(2))
                .collect();
            let mut trial = nested_frame_trial(
                role,
                frame_offset,
                &table,
                rng.next() as u32,
                false,
                format!("{role:?} seed {seed:#x}"),
            );
            enter_nested_loop(&mut trial, true);
            let (outcome, retired) = trial.compare(32);
            assert_eq!(outcome, RunOutcome::Budget);
            assert!(retired >= 32);
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
            trial.compare_epilogue();
        }
    }
}

fn observe_registers(a: &mut CodeAssembler) {
    for (i, reg) in [eax, ecx, edx, ebx, esp, ebp, esi, edi]
        .into_iter()
        .enumerate()
    {
        a.mov(dword_ptr(RESULTS + 4 * i as u32), reg).unwrap();
    }
    for (i, reg) in [xmm0, xmm1, xmm2, xmm3, xmm4, xmm5, xmm6, xmm7]
        .into_iter()
        .enumerate()
    {
        a.movdqu(xmmword_ptr(RESULTS + 32 + 16 * i as u32), reg)
            .unwrap();
    }
    for (i, reg) in [mm0, mm1, mm2, mm3, mm4, mm5, mm6, mm7]
        .into_iter()
        .enumerate()
    {
        a.movq(qword_ptr(RESULTS + 160 + 8 * i as u32), reg)
            .unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Integer,
    Frame,
    CarriedFrame,
    Division,
    Sse,
    Mmx,
    Pointer,
    Indexed,
    EarlyExit,
    FrameEscape,
}

const SEEDS: [u64; 4] = [1, 0x9e37_79b9, 0x1234_5678_9abc_def0, 0xd1ff_e2e7_a640_0241];

fn generated(shape: Shape, seed: u64) {
    let mut rng = Rng(seed);
    let count = 16 + rng.below(12) as u32;
    let early_count = 2 + rng.below(4) as i32;
    let divisor = 2 + rng.below(29) as i32;
    let displacement = 4 * rng.below(8) as i32;
    let image = Image::assemble(
        |a, head, stop| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            match shape {
                Shape::Integer => {
                    for _ in 0..4 {
                        let op = rng.below(7);
                        alu_imm(a, op, eax, rng.imm());
                        if rng.below(2) == 0 {
                            a.adc(eax, rng.imm()).unwrap();
                        } else {
                            a.sbb(eax, rng.imm()).unwrap();
                        }
                    }
                }
                Shape::Frame | Shape::CarriedFrame => {
                    if matches!(shape, Shape::CarriedFrame) {
                        a.add(eax, dword_ptr(esp - 8)).unwrap();
                    }
                    a.mov(dword_ptr(esp - 8), eax).unwrap();
                    a.add(word_ptr(esp - 7), rng.below(256) as u32).unwrap();
                    a.movzx(edx, byte_ptr(esp - 6)).unwrap();
                    a.add(eax, dword_ptr(esp - 8)).unwrap();
                }
                Shape::Division => {
                    a.cdq().unwrap();
                    a.mov(ebx, divisor).unwrap();
                    a.idiv(ebx).unwrap();
                    a.add(eax, edx).unwrap();
                }
                Shape::Sse => {
                    a.cvtsi2sd(xmm1, eax).unwrap();
                    if rng.below(2) == 0 {
                        a.addsd(xmm0, xmm1).unwrap();
                    } else {
                        a.subsd(xmm0, xmm1).unwrap();
                    }
                    a.cvttsd2si(eax, xmm0).unwrap();
                }
                Shape::Mmx => {
                    a.movd(mm1, eax).unwrap();
                    if rng.below(2) == 0 {
                        a.paddd(mm0, mm1).unwrap();
                    } else {
                        a.psubd(mm0, mm1).unwrap();
                    }
                    a.pxor(mm2, mm0).unwrap();
                    a.movd(eax, mm2).unwrap();
                }
                Shape::Pointer => {
                    a.mov(eax, dword_ptr(eax)).unwrap();
                    a.add(eax, ecx).unwrap();
                }
                Shape::Indexed => {
                    a.mov(dword_ptr(ebx + eax * 4 + displacement), ecx).unwrap();
                }
                Shape::EarlyExit => {
                    a.cmp(ecx, early_count).unwrap();
                    a.je(stop).unwrap();
                }
                Shape::FrameEscape => {
                    a.mov(dword_ptr(esp - 8), eax).unwrap();
                    a.lea(edx, esp - 8).unwrap();
                    a.mov(dword_ptr(edi + 0x400), edx).unwrap();
                    a.mov(edx, dword_ptr(edi + 0x400)).unwrap();
                    a.mov(dword_ptr(edx), ecx).unwrap();
                    a.add(eax, dword_ptr(esp - 8)).unwrap();
                }
            }
            a.mov(dword_ptr(edi), eax).unwrap();
            a.add(esi, 4).unwrap();
            a.add(edi, 4).unwrap();
            latch(a, head);
        },
        observe_registers,
    );

    let mut state = initial(count);
    state.regs[3] = DATA + 0x2000;
    state.eflags |= rng.next() as u32 & 0x8d5;
    state.xmm[0][8..].copy_from_slice(&rng.next().to_le_bytes());
    state.xmm[0][..8].copy_from_slice(&3.5f64.to_le_bytes());
    // The existing scalar forms require sticky precision on entry.
    state.mxcsr |= 0x20;
    let words: Vec<u8> = (0..count)
        .flat_map(|_| {
            let word = match shape {
                Shape::Sse => rng.below(31) as u32,
                Shape::Pointer => DATA + 0x800 + 4 * rng.below(64) as u32,
                Shape::Indexed => rng.below(128) as u32,
                _ => rng.next() as u32,
            };
            word.to_le_bytes()
        })
        .collect();
    let pointed: Vec<u8> = (0..256).map(|_| rng.next() as u8).collect();
    for baseline_only in [false, true] {
        for fuel in [32, 4096] {
            let mut trial = Trial::new(
                &image,
                &state,
                format!("{shape:?} seed {seed:#x} fuel {fuel}"),
                &[],
                |m| {
                    m.write(DATA, &words).unwrap();
                    m.write(DATA + 0x800, &pointed).unwrap();
                },
            );
            trial
                .live
                .native
                .as_mut()
                .unwrap()
                .set_baseline_only(baseline_only);
            if !baseline_only {
                trial.install();
            }

            let (outcome, retired) = trial.compare(fuel);
            if fuel == 32 {
                assert_eq!(outcome, RunOutcome::Budget);
                assert!(retired >= fuel);
                assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
            } else {
                assert_eq!(outcome, RunOutcome::ReachedStop);
            }
            assert_eq!(
                trial.live.state.regs[1],
                if matches!(shape, Shape::EarlyExit) {
                    early_count as u32
                } else {
                    0
                }
            );
            trial.compare_epilogue();
        }
    }
}

// spec: A64-OPT-9 A64-OPT-13
#[test]
fn seeded_loops_match_at_the_stop_and_at_every_owner_exit() {
    for shape in [
        Shape::Integer,
        Shape::Frame,
        Shape::CarriedFrame,
        Shape::Division,
        Shape::Sse,
        Shape::Mmx,
    ] {
        for seed in SEEDS {
            generated(shape, seed);
        }
    }
}

// spec: A64-OPT-9
#[test]
fn seeded_loops_with_pointer_reads_indexed_stores_early_exits_and_stack_escapes() {
    for shape in [
        Shape::Pointer,
        Shape::Indexed,
        Shape::EarlyExit,
        Shape::FrameEscape,
    ] {
        for seed in SEEDS {
            generated(shape, seed);
        }
    }
}

// spec: A64-OPT-9, A64-FLAG-2, A64-FLAG-4
#[test]
fn seeded_integer_memory_forms_and_flag_consumers() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        let image = Image::assemble(
            |a, head, _| {
                a.mov(eax, dword_ptr(0x10).fs()).unwrap();
                a.mov(ebx, dword_ptr(0x14).fs()).unwrap();
                a.bt(dword_ptr(esi), 31).unwrap();
                a.cmovb(eax, ebx).unwrap();
                a.cmovb(ebx, dword_ptr(esi + 4)).unwrap();
                a.setb(ah).unwrap();
                a.movsx(dx, byte_ptr(esi + 1)).unwrap();
                a.movzx(ebp, word_ptr(esi + 2)).unwrap();
                a.bswap(eax).unwrap();
                a.shl(ah, 9).unwrap();
                a.sar(dx, 16).unwrap();
                a.setb(al).unwrap();
                a.push(dword_ptr(esi)).unwrap();
                a.pop(edx).unwrap();
                a.mul(ebx).unwrap();
                a.seto(byte_ptr(edi)).unwrap();
                a.setb(byte_ptr(edi + 1)).unwrap();
                a.imul(dword_ptr(esi + 4)).unwrap();
                a.seto(byte_ptr(edi + 2)).unwrap();
                a.setb(byte_ptr(edi + 3)).unwrap();
                a.adc(byte_ptr(esi + 1), ah).unwrap();
                a.sbb(word_ptr(esi + 2), dx).unwrap();
                a.adc(dword_ptr(esi + 4), eax).unwrap();
                a.sbb(bx, word_ptr(esi + 4)).unwrap();
                a.seto(byte_ptr(edi + 4)).unwrap();
                a.setb(byte_ptr(edi + 5)).unwrap();
                a.sete(byte_ptr(edi + 6)).unwrap();
                a.setp(byte_ptr(edi + 7)).unwrap();
                a.mov(dword_ptr(edi + 8), eax).unwrap();
                a.mov(dword_ptr(edi + 12), edx).unwrap();
                a.add(esi, 8).unwrap();
                a.add(edi, 16).unwrap();
                latch(a, head);
            },
            observe_registers,
        );
        let mut state = initial(8);
        state.fs_base = DATA + 0x800;
        let mut words: Vec<u8> = (0..64).map(|_| rng.next() as u8).collect();
        words[3] |= 0x80;
        let mut trial = Trial::new(
            &image,
            &state,
            format!("integer memory seed {seed:#x}"),
            &[],
            |m| {
                m.write(DATA, &words).unwrap();
                m.write(state.fs_base + 0x10, &0xfedc_ba89u32.to_le_bytes())
                    .unwrap();
                m.write(state.fs_base + 0x14, &0x8000_0001u32.to_le_bytes())
                    .unwrap();
            },
        );
        trial.install();
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .resident_arrivals(image.head)
                .unwrap()
                > 0
        );
        trial.compare_epilogue();
    }
}

// spec: A64-OPT-9, A64-FLAG-2
#[test]
fn seeded_rotates_keep_flags_for_zero_and_mask_cl() {
    for seed in SEEDS {
        let input = Rng(seed).next() as u32;
        let image = Image::assemble(
            |a, head, _| {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.mov(ebx, eax).unwrap();
                a.cmp(edx, 1).unwrap();
                a.rol(eax, cl).unwrap();
                a.setb(byte_ptr(edi)).unwrap();
                a.seto(byte_ptr(edi + 1)).unwrap();
                a.sets(byte_ptr(edi + 2)).unwrap();
                a.ror(ebx, cl).unwrap();
                a.setb(byte_ptr(edi + 3)).unwrap();
                a.seto(byte_ptr(edi + 4)).unwrap();
                a.rol(eax, 1).unwrap();
                a.ror(ebx, 31).unwrap();
                a.rol(eax, 32).unwrap();
                a.ror(ebx, 33).unwrap();
                a.setb(byte_ptr(edi + 5)).unwrap();
                a.seto(byte_ptr(edi + 6)).unwrap();
                a.mov(dword_ptr(edi + 8), eax).unwrap();
                a.mov(dword_ptr(edi + 12), ebx).unwrap();
                a.add(edi, 16).unwrap();
                a.sub(ecx, 1).unwrap();
                a.jae(head).unwrap();
            },
            observe_registers,
        );
        let mut state = initial(33);
        state.regs[2] = 0x8000_0000;
        let mut trial = Trial::new(&image, &state, format!("rotate seed {seed:#x}"), &[], |m| {
            m.write(DATA, &input.to_le_bytes()).unwrap();
        });
        trial.install();
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        trial.compare_epilogue();
    }
}

// spec: A64-OPT-9, A64-MEM-5
#[test]
fn a_false_cmov_still_faults_on_its_memory_source() {
    let image = Image::loop_body(|a, head, _| {
        a.cmp(ecx, ecx).unwrap();
        a.cmovne(eax, dword_ptr(esi)).unwrap();
        a.add(esi, 4).unwrap();
        latch(a, head);
    });
    let mut state = initial(4);
    let boundary = SPECIAL + HOST_PAGE as u32;
    state.regs[6] = boundary - 4;
    let mut trial = Trial::new(&image, &state, "false cmov", &[], |m| {
        m.map(SPECIAL, HOST_PAGE, READ).unwrap();
        m.map(boundary, HOST_PAGE, 0).unwrap();
    });
    trial.install();
    let (outcome, retired) = trial.compare(128);
    assert!(matches!(outcome, RunOutcome::ReadFault { address, .. } if address == boundary));
    assert_eq!(retired, 7);
    assert!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .diagnostics
            .resident_cold_exits
            > 0
    );
}

// spec: A64-OPT-4, A64-OPT-9, A64F-FP-5
#[test]
fn sse_invalid_results_resume_when_mxcsr_invalid_is_already_set() {
    let image = Image::loop_body(|a, head, _| {
        a.comisd(xmm0, xmm1).unwrap();
        a.setp(al).unwrap();
        a.ucomisd(xmm1, xmm0).unwrap();
        a.setp(bl).unwrap();
        a.movaps(xmm2, xmm0).unwrap();
        a.cmppd(xmm2, xmm1, 1).unwrap();
        a.cvttsd2si(edx, xmm0).unwrap();
        latch(a, head);
    });
    let mut state = initial(4);
    state.mxcsr |= 0x21;
    state.xmm[0][..8].copy_from_slice(&0x7ff8_0000_0000_1234u64.to_le_bytes());
    state.xmm[1][..8].copy_from_slice(&0x7ff0_0000_0000_5678u64.to_le_bytes());
    state.xmm[1][8..].copy_from_slice(&1f64.to_le_bytes());
    let mut trial = Trial::new(&image, &state, "SSE masked invalid", &[], |_| {});
    assert!(trial.try_install_at(state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(image.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);
}

// spec: A64-OPT-4, A64-OPT-9, A64F-FP-5
#[test]
fn phase3_dynamic_mxcsr_sticky_reuses_single_resident_version() {
    // 1) Resident SSE loop compiled at MXCSR=0x1fa0 (DE=0, IE=0, PE=1) runs
    // with 0 cold exits on `min_subnormal * 2^24` when entered with DE=1 (0x1fa2),
    // and still catches and commits DE=1 when entered with DE=0 (0x1fa0).
    let sse_image = Image::loop_body(|a, head, _| {
        a.mulss(xmm0, xmm1).unwrap();
        a.addss(xmm0, xmm1).unwrap();
        a.movss(dword_ptr(edi), xmm0).unwrap();
        latch(a, head);
    });
    let mut compile_state = initial(4);
    compile_state.mxcsr = 0x1fa0;
    compile_state.xmm[0][..4].copy_from_slice(&1.5f32.to_le_bytes());
    compile_state.xmm[1][..4].copy_from_slice(&2.0f32.to_le_bytes());

    // Enter with DE=1 and adversarial `min_subnormal * 2^24`: must hit the
    // existing resident version with 0 cold exits and match Tier-0 bit-for-bit.
    let mut de_set = compile_state.clone();
    de_set.mxcsr = 0x1fa2;
    de_set.xmm[0][..4].copy_from_slice(&1u32.to_le_bytes());
    de_set.xmm[1][..4].copy_from_slice(&0x4b80_0000u32.to_le_bytes());
    let mut trial = Trial::new(&sse_image, &de_set, "SSE dynamic DE=1", &[], |_| {});
    assert!(trial.try_install_at(compile_state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(sse_image.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);

    // Enter with DE=0 and `min_subnormal * 2^24`: must bail and set DE=1.
    let mut de_clear = de_set.clone();
    de_clear.mxcsr = 0x1fa0;
    let mut trial = Trial::new(&sse_image, &de_clear, "SSE dynamic DE=0", &[], |_| {});
    assert!(trial.try_install_at(compile_state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.state.mxcsr & 2, 2);

    // 2) STMXCSR loop compiled at 0x1f80 reuses the same resident version for 0x1f85.
    let stmxcsr_image = Image::loop_body(|a, head, _| {
        a.stmxcsr(dword_ptr(edi)).unwrap();
        latch(a, head);
    });
    let mut base_state = initial(4);
    base_state.mxcsr = 0x1f80;
    let mut sticky_state = base_state.clone();
    sticky_state.mxcsr = 0x1f85;
    let mut trial = Trial::new(
        &stmxcsr_image,
        &sticky_state,
        "STMXCSR dynamic",
        &[],
        |_| {},
    );
    assert!(trial.try_install_at(base_state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(stmxcsr_image.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);
}

// spec: A64-OPT-2, A64-OPT-9, A64F-FP-5
#[test]
fn resident_admits_sse_packed_conversions_and_cvttss2si() {
    // 1) Compute -> CVTTPS2DQ -> store loop installs resident with 0 cold exits,
    // preserves MXCSR.DE == 0 on subnormal f32 inputs, and bails cleanly on NaN/Inf.
    let ps2dq_image = Image::loop_body(|a, head, _| {
        a.movdqu(xmm0, xmmword_ptr(esi)).unwrap();
        a.cvttps2dq(xmm1, xmm0).unwrap();
        a.movdqu(xmmword_ptr(edi), xmm1).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    let mut state = initial(4);
    state.mxcsr = 0x1fa0;
    let init_normal = |m: &mut adv_cpu_core::Memory| {
        for i in 0..16u32 {
            let val = if i == 1 {
                f32::from_bits(1) // subnormal f32 -> 0 without setting MXCSR.DE
            } else {
                (i as f32 - 5.5) * 3.25
            };
            m.write(DATA + i * 4, &val.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(&ps2dq_image, &state, "resident CVTTPS2DQ", &[], init_normal);
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(ps2dq_image.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);
    assert_eq!(trial.live.state.mxcsr & 2, 0, "CVTTPS2DQ must not set DE");

    // Adversarial NaN / -2^31 / +2^31 lanes bail cleanly to Tier 1 and match Tier 0.
    let init_edge = |m: &mut adv_cpu_core::Memory| {
        let vals = [
            1.75f32,
            -2147483648.0,
            2147483648.0,
            f32::NAN,
            -3.9,
            f32::INFINITY,
            0.0,
            -0.0,
        ];
        for (i, v) in vals.into_iter().enumerate() {
            m.write(DATA + i as u32 * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut edge_state = initial(2);
    edge_state.mxcsr = 0x1fa0;
    let mut trial = Trial::new(
        &ps2dq_image,
        &edge_state,
        "resident CVTTPS2DQ edge bail",
        &[],
        init_edge,
    );
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.state.mxcsr & 1, 1, "NaN/+2^31 must set IE");

    // 2) CVTDQ2PS -> CVTPS2DQ -> CVTDQ2PD -> CVTTPD2DQ -> CVTTSS2SI pipeline installs resident.
    let pipe_image = Image::loop_body(|a, head, _| {
        a.movdqu(xmm0, xmmword_ptr(esi)).unwrap();
        a.cvtdq2ps(xmm1, xmm0).unwrap();
        a.cvtps2dq(xmm2, xmm1).unwrap();
        a.cvtdq2pd(xmm3, xmm2).unwrap();
        a.cvttpd2dq(xmm4, xmm3).unwrap();
        a.cvtpd2dq(xmm5, xmm3).unwrap();
        a.paddd(xmm4, xmm5).unwrap();
        a.cvttss2si(eax, xmm1).unwrap();
        a.movdqu(xmmword_ptr(edi), xmm4).unwrap();
        a.mov(dword_ptr(edi + 16), eax).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 32).unwrap();
        latch(a, head);
    });
    let init_ints = |m: &mut adv_cpu_core::Memory| {
        for i in 0..16i32 {
            let v = (i - 7) * 13;
            m.write(DATA + i as u32 * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &pipe_image,
        &state,
        "resident SSE packed/scalar conv pipeline",
        &[],
        init_ints,
    );
    assert!(trial.try_install_at(state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(pipe_image.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);
}

// spec: A64-OPT-2, A64-OPT-6
#[test]
fn phase4_cross_channel_slp_resident_execution_and_cold_fault() {
    let image = Image::loop_body(|a, head, _| {
        for k in 0..4 {
            a.fld(dword_ptr(esp + 0x20 + k * 4)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(esp + 0x40 + k * 4)).unwrap();
            a.fnstcw(word_ptr(esp + 0x14)).unwrap();
            a.movzx(eax, word_ptr(esp + 0x14)).unwrap();
            a.or(eax, 0xc00).unwrap();
            a.mov(word_ptr(esp + 0x16), ax).unwrap();
            a.fldcw(word_ptr(esp + 0x16)).unwrap();
            a.fistp(dword_ptr(esp + 0x10)).unwrap();
            a.fldcw(word_ptr(esp + 0x14)).unwrap();
            a.mov(eax, dword_ptr(esp + 0x10)).unwrap();
            a.mov(dword_ptr(edi + k * 4), eax).unwrap();
        }
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
        // Normalize the empty scratch slot popped by `fistp` after loop exit.
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut state = initial(8);
    state.x87.control = 0x003f; // PC=24, nearest (FISTP chops via FLDCW)
    state.x87.status = 0x20;
    state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(
            1.0f32 / 3.0,
        )));
    state.x87.push(adv_cpu_core::floating::fast::extended(0.0));

    let init_mem = |m: &mut adv_cpu_core::Memory| {
        for k in 0..4u32 {
            let s = (1.1f32 + k as f32 * 0.7).to_le_bytes();
            let b = (10.3f32 + k as f32 * 1.3).to_le_bytes();
            m.write(FRAME + 0x20 + k * 4, &s).unwrap();
            m.write(FRAME + 0x40 + k * 4, &b).unwrap();
        }
    };

    let mut trial = Trial::new(&image, &state, "PC=24 4-ch SLP", &[], init_mem);
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(image.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);

    // Cold exit (`FrameDisjoint`) right between `fadd` and `fistp` in channel 2
    // on real AArch64 hardware exercises `Recipe::VecLane` (st0) and
    // `Recipe::C1Vec` (x87.c1) through `RegisterDump` materialization, then
    // resumes and finishes matching Tier-0 bit-for-bit.
    let fault_image = Image::loop_body(|a, head, _| {
        for k in 0..4 {
            a.fld(dword_ptr(esp + 0x20 + k * 4)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(esp + 0x40 + k * 4)).unwrap();
            if k == 2 {
                a.mov(edx, dword_ptr(esi)).unwrap();
                a.mov(dword_ptr(edx), eax).unwrap();
            }
            a.fnstcw(word_ptr(esp + 0x14)).unwrap();
            a.movzx(eax, word_ptr(esp + 0x14)).unwrap();
            a.or(eax, 0xc00).unwrap();
            a.mov(word_ptr(esp + 0x16), ax).unwrap();
            a.fldcw(word_ptr(esp + 0x16)).unwrap();
            a.fistp(dword_ptr(esp + 0x10)).unwrap();
            a.fldcw(word_ptr(esp + 0x14)).unwrap();
            a.mov(eax, dword_ptr(esp + 0x10)).unwrap();
            a.mov(dword_ptr(edi + k * 4), eax).unwrap();
        }
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let init_fault_mem = |m: &mut adv_cpu_core::Memory| {
        init_mem(m);
        // Iter 0 stores to DATA+0x200 (disjoint from frame); iter 1 stores to
        // FRAME+0x38 (inside frame range [0x10..0x50), without corrupting the
        // f32 inputs at 0x20..0x2c or 0x40..0x4c) -> triggers in-body
        // `FrameDisjoint` mid-channel 2, then iters 2..7 re-enter resident!
        let addrs = [
            DATA + 0x200,
            FRAME + 0x38,
            DATA + 0x204,
            DATA + 0x208,
            DATA + 0x20c,
            DATA + 0x210,
            DATA + 0x214,
            DATA + 0x218,
        ];
        for (i, addr) in addrs.into_iter().enumerate() {
            m.write(DATA + i as u32 * 4, &addr.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &fault_image,
        &state,
        "PC=24 4-ch SLP cold exit",
        &[],
        init_fault_mem,
    );
    assert!(trial.try_install_at(state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.diagnostics.resident_cold_exits > 0);
}

// spec: A64-TR-9, A64-OPT-10
#[test]
fn phase4_independent_fp_vector_strips_and_serial_prefix_recovery() {
    // 1) 4-wide .4s PC=24 independent FP strip: dst[i] = src[i] * st1 + st0.
    // Verifies vector batch execution on normal inputs, plus mid-strip pre-store
    // bailout and exact serial-prefix recovery on subnormal, NaN, and underflow.
    let f32_strip = Image::loop_body(|a, head, _| {
        a.fld(dword_ptr(esi)).unwrap();
        a.fmul_2(st0, st2).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(edi)).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut state = initial(32);
    state.x87.control = 0x003f; // PC=24, nearest
    state.x87.status = 0x20;
    state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(1.25f32))); // st(1) after bias
    state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(0.5f32))); // st(0) = bias

    let init_f32_normal = |m: &mut adv_cpu_core::Memory| {
        for i in 0..32u32 {
            let v = (i as f32 - 12.0) * 0.75;
            m.write(DATA + i * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &f32_strip,
        &state,
        "PC=24 .4s FP strip",
        &[],
        init_f32_normal,
    );
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert_eq!(
        native.vector_strips(),
        7,
        "expected 7 completed .4s strips (28 vector + 4 scalar tail = 32 iters)"
    );
    assert_eq!(native.diagnostics.fp.fp_vector_strips, 7);
    assert!(native.diagnostics.fp.fp_fast_completions >= 7);
    assert_eq!(native.diagnostics.fp.fp_speculation_failures, 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);

    // 1-iteration call must report 0 completed strips (unlike pre-guard vector_regions).
    let mut one_iter = state.clone();
    one_iter.regs[1] = 1;
    let mut trial = Trial::new(
        &f32_strip,
        &one_iter,
        "PC=24 1-iter completes 0 strips",
        &[],
        init_f32_normal,
    );
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.native.as_ref().unwrap().vector_strips(), 0);

    // Mid-strip subnormal (lane 1 of strip 3) + NaN (lane 2 of strip 5) bail
    // pre-store and recover via exact serial prefix after exactly 3 strips.
    let init_f32_edge = |m: &mut adv_cpu_core::Memory| {
        init_f32_normal(m);
        m.write(DATA + 13 * 4, &1u32.to_le_bytes()).unwrap(); // min subnormal -> DE
        m.write(DATA + 22 * 4, &0x7fc0_0001u32.to_le_bytes())
            .unwrap(); // qNaN
    };
    let mut trial = Trial::new(
        &f32_strip,
        &state,
        "PC=24 .4s FP strip mid-strip subnormal/NaN bail",
        &[],
        init_f32_edge,
    );
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert_eq!(
        native.vector_strips(),
        5,
        "strips 0, 1, 2, 4, 6 commit; only strips 3 (subnormal) and 5 (NaN) bail pre-store"
    );
    assert_eq!(native.diagnostics.fp.fp_vector_strips, 5);
    assert!(native.diagnostics.fp.fp_fast_completions >= 5);
    assert!(native.diagnostics.fp.fp_speculation_failures >= 2);
    assert!(native.diagnostics.fp.fp_speculation_replays >= 2);
    assert!(native.diagnostics.fp.fp_replayed_instructions >= 8);
    assert!(native.diagnostics.fp.fp_validation_failures >= 2);
    assert_eq!(
        trial.live.state.x87.status & 2,
        2,
        "subnormal lane must raise x87 DE"
    );

    // P1 repro: PC=24 min-normal premature rounding:
    // ((2^-126 * (1 - 2^-24)) - 2^-126) * 2^126 must stay in extended exponent
    // and write -2^-24 (0xb380_0000), not +0.0.
    let min_normal_loop = Image::loop_body(|a, head, _| {
        a.fld(dword_ptr(esi)).unwrap();
        a.fmul_2(st0, st3).unwrap(); // * (1 - 2^-24)
        a.fsub_2(st0, st2).unwrap(); // - 2^-126
        a.fmul_2(st0, st1).unwrap(); // * 2^126
        a.fstp(dword_ptr(edi)).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut mn_state = initial(16);
    mn_state.x87.control = 0x003f; // PC=24, nearest
    mn_state.x87.status = 0x20;
    let one_minus_eps = f32::from_bits(0x3f7f_ffff); // 1 - 2^-24
    let min_norm = f32::MIN_POSITIVE; // 2^-126
    let scale_up = f32::from_bits(0x7e80_0000); // 2^126
    mn_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(
            one_minus_eps,
        ))); // st(3) after fld
    mn_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(min_norm))); // st(2)
    mn_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(scale_up))); // st(1)
    let init_mn = |m: &mut adv_cpu_core::Memory| {
        for i in 0..16u32 {
            let v = if i == 5 { min_norm } else { 1.0f32 };
            m.write(DATA + i * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &min_normal_loop,
        &mn_state,
        "PC=24 min-normal tininess-before-rounding bail",
        &[],
        init_mn,
    );
    assert!(trial.try_install_at(mn_state));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    let mut got_bits = [0u8; 4];
    trial
        .live
        .memory
        .read_into(OUTPUT + 5 * 4, &mut got_bits)
        .unwrap();
    assert_eq!(
        u32::from_le_bytes(got_bits),
        0xb380_0000,
        "expected exact -2^-24 (0xb380_0000), not prematurely rounded +0.0"
    );

    // Underflow-to-zero on Mul (`1e-25 * 1e-25 == 0.0`) must bail pre-store and
    // raise x87 UE.
    let mut uf_state = initial(16);
    uf_state.x87.control = 0x003f;
    uf_state.x87.status = 0x20;
    uf_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(1e-25f32)));
    uf_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(0.0));
    let init_f32_uf = |m: &mut adv_cpu_core::Memory| {
        for i in 0..16u32 {
            let v = if i == 9 { 1e-25f32 } else { 1.0f32 };
            m.write(DATA + i * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &f32_strip,
        &uf_state,
        "PC=24 .4s FP strip underflow-to-zero bail",
        &[],
        init_f32_uf,
    );
    assert!(trial.try_install_at(uf_state));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    assert_eq!(
        trial.live.state.x87.status & 0x10,
        0x10,
        "mul underflow to zero must raise x87 UE"
    );

    // Inexact-f32 loop-invariant st(1) (f64 1.0/3.0) must fail BroadcastExactF32
    // pre-store and match Tier 0 bit-for-bit via scalar fallback.
    let mut inexact_state = initial(16);
    inexact_state.x87.control = 0x003f;
    inexact_state.x87.status = 0x20;
    inexact_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(1.0 / 3.0));
    inexact_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(0.5));
    let mut trial = Trial::new(
        &f32_strip,
        &inexact_state,
        "PC=24 .4s FP strip inexact-f32 invariant bail",
        &[],
        init_f32_normal,
    );
    assert!(trial.try_install_at(inexact_state));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    assert_eq!(
        trial.live.native.as_ref().unwrap().vector_strips(),
        0,
        "inexact-f32 invariant must bail strip 0 before storing"
    );

    // 2) 2-wide .2d PC=53 FP-to-int32 strip: dst_i32[i] = trunc(src_f64[i] * s + b),
    // including mid-strip i32 overflow bailout (IE + 0x8000_0000).
    let f64_to_i32 = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul_2(st0, st2).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fistp(dword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut d_state = initial(16);
    d_state.x87.control = 0x023f; // PC=53, nearest (FISTP rounds to nearest-even)
    d_state.x87.status = 0x20;
    d_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(1.5));
    d_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(2.25));
    let init_f64 = |m: &mut adv_cpu_core::Memory| {
        for i in 0..16u32 {
            let v = (i as f64 - 6.5) * 10.0;
            m.write(DATA + i * 8, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &f64_to_i32,
        &d_state,
        "PC=53 .2d FP->i32 strip",
        &[],
        init_f64,
    );
    assert!(trial.try_install_at(d_state.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert_eq!(
        native.vector_strips(),
        7,
        "expected 7 completed .2d FP->i32 strips (14 vector + 2 scalar tail = 16 iters)"
    );
    assert_eq!(native.diagnostics.resident_cold_exits, 0);

    let init_f64_ovf = |m: &mut adv_cpu_core::Memory| {
        init_f64(m);
        m.write(DATA + 7 * 8, &3.0e9f64.to_le_bytes()).unwrap();
    };
    let mut trial = Trial::new(
        &f64_to_i32,
        &d_state,
        "PC=53 .2d FP->i32 overflow bail",
        &[],
        init_f64_ovf,
    );
    assert!(trial.try_install_at(d_state.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    // The raised IE passes through the form, so it enters again after iter 7.
    assert_eq!(
        trial.live.native.as_ref().unwrap().vector_strips(),
        6,
        "strips 0..2 commit before lane 1 of strip 3 (iter 7) overflows, then 4..6"
    );
    assert_eq!(
        trial.live.state.x87.status & 1,
        1,
        "i32 overflow must raise IE"
    );

    // 2b) Plain f64 -> f64 (`FSTP m64`) .2d strip vectorizes cleanly.
    let f64_to_f64 = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul_2(st0, st2).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut d32_state = d_state.clone();
    d32_state.regs[1] = 32;
    let init_f64_32 = |m: &mut adv_cpu_core::Memory| {
        for i in 0..32u32 {
            let v = (i as f64 - 11.5) * 4.25;
            m.write(DATA + i * 8, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &f64_to_f64,
        &d32_state,
        "PC=53 .2d FSTP m64 strip",
        &[],
        init_f64_32,
    );
    assert!(trial.try_install_at(d32_state));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert_eq!(
        native.vector_strips(),
        15,
        "expected 15 completed .2d FSTP m64 strips (30 vector + 2 scalar tail)"
    );
    assert_eq!(native.diagnostics.resident_cold_exits, 0);

    // 2c) P1 repros: mixed f64->i32 + u32 copy, and mixed f64->i32 + byte movzx.
    // Neither may corrupt the integer stream or panic on a 2-byte transfer.
    let mixed_u32 = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul_2(st0, st2).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fistp(dword_ptr(edi)).unwrap();
        a.mov(eax, dword_ptr(ebx)).unwrap();
        a.mov(dword_ptr(edx), eax).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 4).unwrap();
        a.add(ebx, 4).unwrap();
        a.add(edx, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut mix_state = d_state.clone();
    mix_state.regs[3] = DATA + 0x400; // ebx = u32 input stream
    mix_state.regs[2] = OUTPUT + 0x400; // edx = u32 output stream
    let init_mixed = |m: &mut adv_cpu_core::Memory| {
        init_f64(m);
        for i in 0..16u32 {
            let v = 0xab00u32 + i;
            m.write(DATA + 0x400 + i * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut trial = Trial::new(
        &mixed_u32,
        &mix_state,
        "mixed f64->i32 + u32 copy stays scalar",
        &[],
        init_mixed,
    );
    assert!(trial.try_install_at(mix_state.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.native.as_ref().unwrap().vector_strips(), 0);
    let mut copied = [0u8; 4];
    trial
        .live
        .memory
        .read_into(OUTPUT + 0x400 + 4, &mut copied)
        .unwrap();
    assert_eq!(u32::from_le_bytes(copied), 0xab01);

    let mixed_byte = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul_2(st0, st2).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fistp(dword_ptr(edi)).unwrap();
        a.movzx(eax, byte_ptr(ebx)).unwrap();
        a.mov(dword_ptr(edx), eax).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 4).unwrap();
        a.add(ebx, 1).unwrap();
        a.add(edx, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut trial = Trial::new(
        &mixed_byte,
        &mix_state,
        "mixed f64->i32 + byte load does not panic",
        &[],
        init_mixed,
    );
    assert!(trial.try_install_at(mix_state));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.native.as_ref().unwrap().vector_strips(), 0);

    // 3) Loop-carried FP recurrence (`sum += src[i]`) must NOT vectorize.
    let reduction = Image::loop_body(|a, head, _| {
        a.fadd(qword_ptr(esi)).unwrap();
        a.fst(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let mut r_state = initial(16);
    r_state.x87.control = 0x023f; // PC=53, nearest
    r_state.x87.status = 0x20;
    r_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(0.0));
    let mut trial = Trial::new(
        &reduction,
        &r_state,
        "PC=53 FP recurrence stays scalar",
        &[],
        init_f64,
    );
    assert!(trial.try_install_at(r_state));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert_eq!(
        native.vector_regions(),
        0,
        "loop-carried FP recurrence must not vectorize"
    );
}

// spec: A64-OPT-9, A64F-FP-5, A64-MEM-7
#[test]
fn seeded_scalar_sse_memory_forms_cross_a_page() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        let boundary = SPECIAL + HOST_PAGE as u32;
        let image = Image::assemble(
            |a, head, _| {
                a.movsd_2(xmm0, qword_ptr(esi)).unwrap();
                a.movss(xmm1, dword_ptr(esi + 10)).unwrap();
                a.movq(xmm2, qword_ptr(esi)).unwrap();
                a.movd(xmm3, dword_ptr(esi + 10)).unwrap();
                a.cvtsi2ss(xmm4, dword_ptr(esi + 16)).unwrap();
                a.cvtsi2sd(xmm5, dword_ptr(esi + 16)).unwrap();
                a.mulss(xmm1, dword_ptr(esi + 10)).unwrap();
                a.addss(xmm1, dword_ptr(esi + 10)).unwrap();
                a.subss(xmm1, dword_ptr(esi + 10)).unwrap();
                a.divss(xmm1, dword_ptr(esi + 10)).unwrap();
                a.mulsd(xmm0, qword_ptr(esi)).unwrap();
                a.addsd(xmm0, qword_ptr(esi)).unwrap();
                a.subsd(xmm0, qword_ptr(esi)).unwrap();
                a.divsd(xmm0, qword_ptr(esi)).unwrap();
                a.movsd_2(qword_ptr(edi), xmm0).unwrap();
                a.movss(dword_ptr(edi + 8), xmm1).unwrap();
                a.movq(qword_ptr(edi + 12), xmm2).unwrap();
                a.movd(dword_ptr(edi + 20), xmm3).unwrap();
                a.add(edi, 24).unwrap();
                latch(a, head);
            },
            observe_registers,
        );
        let mut state = initial(4);
        state.regs[6] = boundary - 4;
        state.mxcsr |= 0x20;
        state.xmm[0] = [0x55; 16];
        state.xmm[1] = [0xaa; 16];
        state.xmm[4] = [0x55; 16];
        state.xmm[5] = [0x55; 16];
        let double = 1.25 + rng.below(32) as f64;
        let single = 1.75 + rng.below(32) as f32;
        let integer = (rng.next() as u32) | (1 << 24);
        let mut trial = Trial::new(
            &image,
            &state,
            format!("scalar SSE seed {seed:#x}"),
            &[(SPECIAL, 2 * HOST_PAGE)],
            |m| {
                m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
                m.write(boundary - 4, &double.to_le_bytes()).unwrap();
                m.write(boundary + 6, &single.to_le_bytes()).unwrap();
                m.write(boundary + 12, &integer.to_le_bytes()).unwrap();
            },
        );
        trial.live.native.as_mut().unwrap().checks = Checks::All;
        trial.install();
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert_eq!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .diagnostics
                .resident_cold_exits,
            0
        );
        trial.compare_epilogue();
    }
}

// spec: A64-OPT-4, A64-OPT-9, A64F-FP-5, EXEC-CORE-9
#[test]
fn scalar_single_special_values_and_modes_match_reference() {
    let image = Image::loop_body(|a, head, _| {
        a.movaps(xmm1, xmm0).unwrap();
        a.movaps(xmm2, xmm0).unwrap();
        a.movaps(xmm3, xmm0).unwrap();
        a.movaps(xmm4, xmm0).unwrap();
        a.addss(xmm1, dword_ptr(esi)).unwrap();
        a.subss(xmm2, dword_ptr(esi)).unwrap();
        a.mulss(xmm3, dword_ptr(esi)).unwrap();
        a.divss(xmm4, dword_ptr(esi)).unwrap();
        latch(a, head);
    });
    for modes in [0, 0x40, 0x8000, 0x8040] {
        for (a, b) in [
            (0x8000_0000u32, 0x3f80_0000u32), // signed zero
            (0, 0),                           // zero divided by zero
            (0x0080_0000, 0x3f00_0000),       // subnormal product
            (0x0000_0001, 0x4000_0000),       // subnormal operand, zero quotient
            (0x0080_0000, 0x0080_0001),       // subnormal difference from normal operands
            (0x7f7f_ffff, 0x4000_0000),       // overflow
            (0x3f80_0000, 0),                 // divide by zero
            (0x7f80_0000, 0xff80_0000),       // infinities, including invalid arithmetic
            (0x7fc0_1234, 0xffc0_5678),       // first quiet NaN's payload
            (0x7fc0_1234, 0xff80_5678),       // quiet and signaling NaNs
            (0xff80_5678, 0x3f80_0000),       // quieting a signaling NaN
        ] {
            let mut state = initial(4);
            state.mxcsr |= if modes == 0 { 0x3f } else { modes };
            state.xmm[0] = [0x55; 16];
            state.xmm[0][..4].copy_from_slice(&a.to_le_bytes());
            let mut trial = Trial::new(
                &image,
                &state,
                format!("scalar SSE MXCSR={:#x} {a:#x}, {b:#x}", state.mxcsr),
                &[],
                |m| m.write(DATA, &b.to_le_bytes()).unwrap(),
            );
            assert_eq!(trial.try_install_at(state), modes == 0);
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
            let native = trial.live.native.as_ref().unwrap();
            if modes == 0 {
                assert!(native.resident_arrivals(image.head).unwrap() > 0);
            }
            assert_eq!(native.diagnostics.resident_cold_exits, 0);
        }
    }
}

// spec: A64-OPT-9, A64-FLAG-3
#[test]
fn a_loop_carried_carry_stays_in_tier1() {
    let image = Image::loop_body(|a, head, _| {
        a.adc(eax, edx).unwrap();
        latch(a, head);
    });
    let mut state = initial(7);
    state.regs[0] = u32::MAX - 1;
    state.regs[2] = 1;
    state.eflags |= 1;
    let mut trial = Trial::new(&image, &state, "loop-carried carry", &[], |_| {});
    assert!(!trial.try_install());
    assert_eq!(trial.compare(8), (RunOutcome::Budget, 10));
    trial.same_state();
    assert_eq!(trial.compare(32), (RunOutcome::ReachedStop, 12));
}

// spec: A64-OPT-6, A64-OPT-9, A64-MEM-5
#[test]
fn a_load_from_a_protected_page_reports_exact_fault_state() {
    let image = Image::loop_body(|a, head, _| {
        a.add(ebx, ecx).unwrap();
        a.mov(dword_ptr(edi), ebx).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(esi, 4).unwrap();
        latch(a, head);
    });
    let boundary = SPECIAL + HOST_PAGE as u32;
    let mut state = initial(8);
    state.regs[6] = boundary - 8;
    let mut trial = Trial::new(
        &image,
        &state,
        "protected load",
        &[(SPECIAL, HOST_PAGE)],
        |m| {
            m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
            m.write(boundary - 8, &0x1234_5678u32.to_le_bytes())
                .unwrap();
            m.write(boundary - 4, &0xfedc_ba98u32.to_le_bytes())
                .unwrap();
            m.map(boundary, HOST_PAGE, 0).unwrap();
        },
    );
    trial.install();
    let run = trial.run_native(128).unwrap();
    assert_eq!((run.exit, run.retired), (Exit::Dispatch, 15));
    assert_eq!(
        trial.reference.run(image.stop, 15).unwrap(),
        RunOutcome::Budget
    );
    trial.same_position_and_memory(15, false);
    trial.same_state();
    let (outcome, retired) = trial.compare(128 - 15);
    assert!(matches!(outcome, RunOutcome::ReadFault { address, .. } if address == boundary));
    assert_eq!(retired, 0);
    assert!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .diagnostics
            .resident_cold_exits
            > 0
    );
}

// spec: A64-OPT-9, A64-MEM-7
#[test]
fn a_store_away_from_code_lines_on_a_watched_page_keeps_code_live() {
    let image = Image::loop_body(|a, head, _| {
        a.mov(dword_ptr(edi), ecx).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
    });
    let mut state = initial(6);
    state.regs[7] = CODE + 0x200;
    let mut trial = Trial::new(&image, &state, "watched page data", &[], |m| {
        m.protect(CODE, HOST_PAGE, READ | WRITE | EXEC).unwrap();
    });
    trial.live.native.as_mut().unwrap().checks = Checks::All;
    trial.install();
    let before = trial
        .live
        .native
        .as_ref()
        .unwrap()
        .diagnostics
        .dropped_units;
    assert_eq!(trial.compare(128), (RunOutcome::ReachedStop, 25));
    assert_eq!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .diagnostics
            .dropped_units,
        before
    );
}

// spec: A64-OPT-9, A64-MEM-5, A64-MEM-7
#[test]
fn a_store_on_a_watched_code_line_invalidates_the_old_instruction() {
    // The immediate of the first instruction at the head.
    let immediate = CODE + 2;
    let image = Image::loop_body(|a, head, _| {
        a.mov(ebx, 0x1234_5678).unwrap();
        a.mov(byte_ptr(edi), cl).unwrap();
        a.mov(edi, immediate).unwrap();
        latch(a, head);
    });
    let mut trial = Trial::new(&image, &initial(4), "watched code line", &[], |m| {
        m.protect(CODE, HOST_PAGE, READ | WRITE | EXEC).unwrap();
    });
    trial.install();
    assert_eq!(trial.compare(128), (RunOutcome::ReachedStop, 21));
    assert_eq!(trial.live.state.regs[3], 0x1234_5602);
    let diagnostics = &trial.live.native.as_ref().unwrap().diagnostics;
    assert!(diagnostics.resident_cold_exits > 0);
    assert!(diagnostics.dropped_units > 0);
}

fn soft_page(memory: &mut Memory, value: u32) {
    memory.map_shared_audio(SPECIAL, PAGE_SIZE).unwrap();
    memory.write(SPECIAL, &value.to_le_bytes()).unwrap();
    let page = memory.pages(SPECIAL, PAGE_SIZE).unwrap().start;
    assert_ne!(memory.native_permissions()[page] & SHARED, 0);
}

// spec: A64-OPT-9, A64-MEM-7, A64-MEM-11
#[test]
fn a_shared_soft_page_completes_loads_and_stores() {
    let image = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(eax, ecx).unwrap();
        a.mov(dword_ptr(esi + 64), eax).unwrap();
        a.adc(ebx, eax).unwrap();
        a.mov(esi, SPECIAL).unwrap();
        latch(a, head);
    });
    let mut trial = Trial::new(
        &image,
        &initial(24),
        "SHARED soft page",
        &[(SPECIAL, PAGE_SIZE)],
        |m| {
            soft_page(m, u32::MAX - 10);
        },
    );
    trial.install();
    assert_eq!(trial.compare(512), (RunOutcome::ReachedStop, 169));
    assert!(trial.live.native.as_ref().unwrap().diagnostics.accesses > 0);
}

// spec: A64-OPT-9, A64-MEM-11
#[test]
fn a_loop_polling_linear_shared_memory_observes_a_device_write() {
    const COUNT: u32 = 1 << 26;
    const VALUE: u8 = 7;
    let image = Image::loop_body(|a, head, stop| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.test(eax, eax).unwrap();
        a.jne(stop).unwrap();
        // Publish progress only after sampling the polled byte. This store
        // is locally disjoint from the load and does not prohibit hoisting.
        a.mov(byte_ptr(esi + 64), cl).unwrap();
        latch(a, head);
    });
    let mut state = initial(COUNT);
    state.regs[6] = SPECIAL;
    let mut trial = Trial::new(
        &image,
        &state,
        "LINEAR polling",
        &[(SPECIAL, HOST_PAGE)],
        |_| {},
    );
    let storage = trial
        .live
        .memory
        .map_shared_audio(SPECIAL, HOST_PAGE)
        .unwrap();
    trial
        .reference
        .memory
        .map_shared_audio(SPECIAL, HOST_PAGE)
        .unwrap();
    let page = trial.live.memory.pages(SPECIAL, HOST_PAGE).unwrap().start;
    assert_eq!(
        trial.live.memory.native_permissions()[page] & (READ | SHARED),
        READ
    );
    trial.install();

    let deadline = Instant::now() + Duration::from_secs(3);
    trial.live.set_deadline(Some(deadline));
    let fuel = 6 * u64::from(COUNT) + 1;
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            ready.wait();
            // The first iteration publishes zero. Wait for a later sample.
            let mut spins = 0u32;
            while storage.load_u8(64) == 0 {
                assert!(Instant::now() < deadline, "guest never published a poll");
                std::hint::spin_loop();
                spins = spins.wrapping_add(1);
                if spins.trailing_zeros() >= 16 {
                    std::thread::yield_now();
                }
            }
            storage.store_u8(0, VALUE);
        });
        ready.wait();
        let outcome = trial.live.run(image.stop, fuel).unwrap();
        writer.join().unwrap();
        assert_eq!(outcome, RunOutcome::ReachedStop);
        assert!(
            Instant::now() < deadline,
            "guest did not observe the write in time"
        );
    });
    assert_eq!(trial.live.state.regs[0], u32::from(VALUE));
    let missed = COUNT - trial.live.state.regs[1];
    assert!((2..COUNT).contains(&missed));

    // Replay the write at the sample that saw it. The number of polls made
    // before the writer ran depends on host scheduling.
    let prefix = 1 + 6 * u64::from(missed);
    assert_eq!(
        trial.reference.run(image.stop, prefix).unwrap(),
        RunOutcome::Budget
    );
    assert_eq!(trial.reference.state.eip, image.head);
    trial.reference.memory.write(SPECIAL, &[VALUE]).unwrap();
    assert_eq!(
        trial.reference.run(image.stop, 3).unwrap(),
        RunOutcome::ReachedStop
    );
    assert_eq!(trial.reference.state.fuel, 0);
    assert_eq!(fuel - trial.live.state.fuel, prefix + 3);
    trial.same_position_and_memory(prefix + 3, true);
    trial.same_state();
}

// spec: A64-OPT-5, A64-OPT-9
#[test]
fn a_read_modify_write_crossing_plain_pages_stays_in_the_form() {
    let image = Image::loop_body(|a, head, _| {
        a.add(dword_ptr(esi), eax).unwrap();
        a.add(esi, 5).unwrap();
        latch(a, head);
    });
    let boundary = SPECIAL + HOST_PAGE as u32;
    let mut state = initial(8);
    state.regs[0] = 0x1234_5678;
    state.regs[6] = boundary - 7;
    for checks in [Checks::Adaptive, Checks::All] {
        let mut trial = Trial::new(
            &image,
            &state,
            "plain cross-page RMW",
            &[(SPECIAL, 2 * HOST_PAGE)],
            |m| {
                m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
                m.write(boundary - 7, &[0x81; 40]).unwrap();
            },
        );
        trial.live.native.as_mut().unwrap().checks = checks;
        trial.live.native.as_mut().unwrap().count_resident_entries = true;
        trial.install();
        assert_eq!(trial.compare(128), (RunOutcome::ReachedStop, 33));
        let diagnostics = &trial.live.native.as_ref().unwrap().diagnostics;
        assert_eq!(diagnostics.resident_cold_exits, 0);
        assert_eq!(diagnostics.resident_page_crossings, 1);
    }
}

// spec: A64-OPT-5, A64-OPT-9, A64-MEM-5
#[test]
fn a_read_modify_write_crossing_into_read_only_memory_has_precise_state() {
    let image = Image::loop_body(|a, head, _| {
        a.add(dword_ptr(esi), eax).unwrap();
        a.add(esi, 4).unwrap();
        latch(a, head);
    });
    let boundary = SPECIAL + HOST_PAGE as u32;
    let mut state = initial(8);
    state.regs[0] = 0x1234_5678;
    state.regs[6] = boundary - 6;
    let mut trial = Trial::new(
        &image,
        &state,
        "cross-page RMW",
        &[(SPECIAL, 2 * HOST_PAGE)],
        |m| {
            m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
            m.write(boundary - 6, &[0x81; 8]).unwrap();
            m.protect(boundary, HOST_PAGE, READ).unwrap();
        },
    );
    trial.install();
    let (outcome, retired) = trial.compare(128);
    assert!(matches!(outcome, RunOutcome::WriteFault { address, .. } if address == boundary));
    assert_eq!(retired, 5);
    let diagnostics = &trial.live.native.as_ref().unwrap().diagnostics;
    assert_eq!(
        diagnostics.resident_cold_exits_by_reason
            [&crate::translate::lower::resident::ResidentCold::PageCross],
        1
    );
    assert_eq!(diagnostics.resident_page_crossings, 0);
}

// spec: A64-OPT-9, A64-MEM-7, A64-MEM-11
#[test]
fn a_hoistable_load_rechecks_the_page_class_between_entries() {
    let image = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(ebx, eax).unwrap();
        latch(a, head);
    });
    let mut state = initial(2);
    state.regs[6] = SPECIAL;
    let mut trial = Trial::new(
        &image,
        &state,
        "hoisted load",
        &[(SPECIAL, PAGE_SIZE)],
        |m| {
            m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
            m.write(SPECIAL, &3u32.to_le_bytes()).unwrap();
        },
    );
    trial.install();
    assert_eq!(trial.compare(128), (RunOutcome::ReachedStop, 9));
    assert_eq!(trial.live.state.regs[3], 6);
    let before = trial
        .live
        .native
        .as_ref()
        .unwrap()
        .diagnostics
        .resident_cold_exits;

    for cpu in [&mut trial.live, &mut trial.reference] {
        cpu.memory.unmap(SPECIAL, HOST_PAGE).unwrap();
        soft_page(&mut cpu.memory, 9);
        cpu.state = state.clone();
    }
    assert_eq!(trial.compare(128), (RunOutcome::ReachedStop, 9));
    assert_eq!(trial.live.state.regs[3], 18);
    assert_eq!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .diagnostics
            .resident_cold_exits,
        before,
        "the PlainPage miss should run Tier 1 without a resident fault"
    );
}

fn vector_image(width: u8) -> Image {
    Image::with_prelude(
        |a, stop| {
            a.test(ecx, ecx).unwrap();
            a.je(stop).unwrap();
        },
        |a, head, _| {
            match width {
                1 => a.movzx(eax, byte_ptr(esi)),
                2 => a.movzx(eax, word_ptr(esi)),
                4 => a.mov(eax, dword_ptr(esi)),
                _ => unreachable!(),
            }
            .unwrap();
            a.xor(eax, 13).unwrap();
            a.and(
                eax,
                match width {
                    1 => 255,
                    2 => 65535,
                    _ => -1,
                },
            )
            .unwrap();
            a.shr(eax, 1).unwrap();
            a.not(eax).unwrap();
            a.imul_3(eax, eax, 3).unwrap();
            a.add(eax, edx).unwrap();
            a.sub(eax, 7).unwrap();
            match width {
                1 => a.mov(byte_ptr(edi), al),
                2 => a.mov(word_ptr(edi), ax),
                4 => a.mov(dword_ptr(edi), eax),
                _ => unreachable!(),
            }
            .unwrap();
            a.add(esi, i32::from(width)).unwrap();
            a.add(edi, i32::from(width)).unwrap();
            latch(a, head);
        },
        observe_registers,
    )
}

fn vector_install(trial: &mut Trial<'_>, at: CpuState, lanes: u8) {
    let compiled = crate::jit_map::collect_vectorized(|| {
        assert!(trial.try_install_at(at), "{}", trial.context)
    });
    assert!(
        compiled.contains(&(trial.head, lanes)),
        "{}: expected {lanes} vector lanes, got {compiled:?}",
        trial.context
    );
}

fn vector_data(seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed);
    (0..4096).map(|_| rng.next() as u8).collect()
}

// spec: A64-OPT-10, A64-OPT-6
#[test]
fn adjacent_vector_transfers_preserve_overlap_alignment_and_tail_state() {
    let image = Image::loop_body(|a, head, _| {
        for i in 0..4 {
            a.movdqa(xmm1, xmmword_ptr(esi + i * 32)).unwrap();
            a.movdqa(xmm2, xmmword_ptr(esi + i * 32 + 16)).unwrap();
            a.movdqa(xmmword_ptr(edi + i * 32), xmm1).unwrap();
            a.movdqa(xmmword_ptr(edi + i * 32 + 16), xmm2).unwrap();
        }
        a.lea(esi, dword_ptr(esi + 128)).unwrap();
        a.lea(edi, dword_ptr(edi + 128)).unwrap();
        latch(a, head);
    });
    for dst in [OUTPUT, DATA + 16, OUTPUT + 1] {
        let mut cpu = initial(29);
        cpu.regs[7] = dst;
        let mut trial = Trial::new(&image, &cpu, "adjacent vectors", &[], |m| {
            m.write(DATA, &vector_data(317)).unwrap();
        });
        vector_install(&mut trial, cpu, 2);
        if dst == OUTPUT + 1 {
            let outcome = trial.live.run(trial.stop, 4096).unwrap();
            assert!(matches!(outcome, RunOutcome::Trap { vector: 13, .. }));
            assert_eq!(outcome, trial.reference.run(trial.stop, 4096).unwrap());
            trial.same_state();
        } else {
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
    }
}

// spec: A64-OPT-6, A64-FLAG-3
#[test]
fn resident_head_load_fault_keeps_arrival_flags() {
    let image = vector_image(1);
    let boundary = SPECIAL + HOST_PAGE as u32;
    for readable in [1, 49] {
        let mut cpu = initial(79);
        cpu.regs[6] = boundary - readable;
        let mut trial = Trial::new(
            &image,
            &cpu,
            format!("head fault after {readable} iterations"),
            &[(SPECIAL, HOST_PAGE)],
            |m| {
                m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                m.write(cpu.regs[6], &[0x35; 49][..readable as usize])
                    .unwrap();
                m.map(boundary, HOST_PAGE, 0).unwrap();
            },
        );
        vector_install(&mut trial, cpu.clone(), 16);
        let (outcome, retired) = trial.compare(4096);
        assert!(matches!(outcome, RunOutcome::ReadFault { address, .. } if address == boundary));
        assert_eq!(retired, 2 + 13 * u64::from(readable));
        assert_eq!(trial.live.state.eip, image.head);
        assert_eq!(trial.live.state.eflags, 0x6);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .diagnostics
                .resident_cold_exits
                > 0
        );
    }
}

// spec: A64-OPT-6, A64-FLAG-3
#[test]
fn resident_head_recovers_flags_from_either_latch() {
    let image = Image::loop_body(|a, head, stop| {
        let mut compare = a.create_label();
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.inc(esi).unwrap();
        a.dec(ebx).unwrap();
        a.jne(compare).unwrap();
        latch(a, head);
        a.jmp(stop).unwrap();
        a.set_label(&mut compare).unwrap();
        a.lea(ecx, dword_ptr(ecx - 1)).unwrap();
        a.cmp(ecx, 100).unwrap();
        a.jb(head).unwrap();
    });
    let boundary = SPECIAL + HOST_PAGE as u32;
    for (path, flags, retired_at_fault) in [(3, 0x3, 21), (0, 0x87, 22)] {
        let mut cpu = initial(7);
        cpu.regs[3] = path;
        cpu.regs[6] = boundary - 3;
        let mut trial = Trial::new(&image, &cpu, format!("latch {path}"), &[], |m| {
            m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
            m.map(boundary, HOST_PAGE, 0).unwrap();
        });
        trial.install();
        let (outcome, retired) = trial.compare(128);
        assert!(matches!(outcome, RunOutcome::ReadFault { address, .. } if address == boundary));
        assert_eq!(retired, retired_at_fault);
        assert_eq!(trial.live.state.eip, image.head);
        assert_eq!(trial.live.state.eflags, flags);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .diagnostics
                .resident_cold_exits
                > 0
        );
    }
}

// spec: A64-OPT-10
#[test]
fn vector_seeded_elementwise_widths_and_exact_tails() {
    for width in [1, 2, 4] {
        let lanes = 16 / width;
        let image = vector_image(width);
        let short = [0, 1, lanes - 1, lanes, lanes + 1, 3 * lanes + 7];
        for count in short
            .map(u32::from)
            .into_iter()
            .chain((width == 1).then_some(5007))
        {
            let mut cpu = initial(count);
            cpu.regs[2] = 0x8765_4321;
            cpu.regs[7] = DATA + 0x2000;
            let data = vector_data(0xcafe + u64::from(count));
            let mut trial = Trial::new(
                &image,
                &cpu,
                format!("width {width}, trip count {count}"),
                &[],
                |m| {
                    m.write(DATA, &data).unwrap();
                    m.write(DATA + 0x1000, &data).unwrap();
                },
            );
            vector_install(&mut trial, cpu, lanes);
            assert_eq!(trial.compare(70_000).0, RunOutcome::ReachedStop);
            trial.compare_epilogue();
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_region_hoists_guards_over_plain_pages() {
    let image = vector_image(1);
    let mut cpu = initial(4096);
    cpu.regs[6] = DATA + 23;
    cpu.regs[7] = DATA + 0x2000 + 61;
    let data = vector_data(829);
    let mut trial = Trial::new(&image, &cpu, "strip-mined byte loop", &[], |m| {
        m.write(DATA, &data).unwrap();
        m.write(DATA + 0x1000, &data[..23]).unwrap();
    });
    vector_install(&mut trial, cpu, 16);
    assert_eq!(
        trial.compare(60_000),
        (RunOutcome::ReachedStop, 2 + 13 * 4096)
    );
    let entries = trial.live.native.as_ref().unwrap().vector_regions();
    assert!(
        (1..=3).contains(&entries),
        "region entry evaluated {entries} times"
    );
}

fn blend_image(indexed: bool) -> Image {
    Image::loop_body(|a, head, _| {
        let mut skip = a.create_label();
        a.movzx(ebp, byte_ptr(esi)).unwrap();
        let mut advance = a.create_label();
        if indexed {
            a.mov(ebp, dword_ptr(ebp * 4 + RESULTS)).unwrap();
            a.cmp(ebp, 255).unwrap();
            a.je(skip).unwrap();
        } else {
            let mut interpolate = a.create_label();
            a.test(ebp, ebp).unwrap();
            a.jz(skip).unwrap();
            a.cmp(ebp, 255).unwrap();
            a.jne(interpolate).unwrap();
            for (i, reg) in [bl, bh, al].into_iter().enumerate() {
                a.mov(reg, byte_ptr(esi + i as i32 + 1)).unwrap();
            }
            for (i, reg) in [bl, bh, al].into_iter().enumerate() {
                a.mov(byte_ptr(edi + i as i32), reg).unwrap();
            }
            a.lea(esi, dword_ptr(esi + 4)).unwrap();
            a.jmp(advance).unwrap();
            a.set_label(&mut interpolate).unwrap();
        }
        for i in 0..3 {
            a.movzx(ebx, byte_ptr(esi + i + 1)).unwrap();
            a.movzx(eax, byte_ptr(edi + i)).unwrap();
            a.sub(ebx, eax).unwrap();
            a.imul_2(ebx, ebp).unwrap();
            a.sar(ebx, 8).unwrap();
            a.add(ebx, eax).unwrap();
            a.mov(byte_ptr(edi + i), bl).unwrap();
        }
        a.set_label(&mut skip).unwrap();
        a.add(esi, 4).unwrap();
        a.set_label(&mut advance).unwrap();
        a.add(edi, 3).unwrap();
        latch(a, head);
    })
}

// spec: A64-OPT-6, A64-OPT-10
#[test]
fn rgb_blend_charges_each_path_and_keeps_partial_registers() {
    let image = blend_image(false);
    for count in [129, 257, 513] {
        let mut state = initial(count);
        state.regs[0] = 0xabcd_1234;
        state.regs[3] = 0x9876_5432;
        let mut pixels = vector_data(31);
        for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel[0] = match i {
                0..=95 | 320..=479 => 255,
                96..=128 | 200 | 238..=256 | 480.. => 0,
                _ => pixel[0].clamp(1, 254),
            };
        }
        let mut trial = Trial::new(
            &image,
            &state,
            format!("direct blend {count}"),
            &[],
            |mem| {
                mem.write(DATA, &pixels).unwrap();
                mem.write(OUTPUT, &vector_data(57)).unwrap();
            },
        );
        vector_install(&mut trial, state, 8);
        assert_eq!(trial.compare(24_000).0, RunOutcome::ReachedStop);
        assert!((1..12).contains(&trial.live.native.as_ref().unwrap().vector_regions()));
    }
}

// spec: A64-OPT-6, A64-OPT-10
#[test]
fn indexed_rgb_blend_checks_weights_and_overlapping_streams() {
    let image = blend_image(true);
    for dst in [OUTPUT, DATA + 16, RESULTS + 60] {
        let mut state = initial(257);
        state.regs[7] = dst;
        let mut pixels = vector_data(17);
        for (index, pixel) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .take(257)
            .enumerate()
        {
            pixel[0] = index as u8;
        }
        let mut trial = Trial::new(
            &image,
            &state,
            format!("indexed blend {dst:#x}"),
            &[],
            |mem| {
                mem.write(DATA, &pixels).unwrap();
                mem.write(OUTPUT, &vector_data(18)).unwrap();
                for i in 0..256u32 {
                    let weight = match i {
                        60 => 0x10001,
                        127 => 0,
                        0 | 209 => 255,
                        _ => i / 2 + 1,
                    };
                    mem.write(RESULTS + i * 4, &u32::to_le_bytes(weight))
                        .unwrap();
                }
            },
        );
        vector_install(&mut trial, state, 8);
        assert_eq!(trial.compare(16_000).0, RunOutcome::ReachedStop);
        if dst == OUTPUT {
            assert!((1..20).contains(&trial.live.native.as_ref().unwrap().vector_regions()));
        }
    }
}

fn interleave_image(channels: usize, unpack: bool) -> Image {
    Image::loop_body(|a, head, _| interleave_body(a, head, channels, unpack))
}

fn interleave_body(a: &mut CodeAssembler, head: CodeLabel, channels: usize, unpack: bool) {
    interleave_bytes(a, channels, unpack);
    a.add(edi, channels as i32).unwrap();
    a.cmp(edi, ecx).unwrap();
    a.jb(head).unwrap();
}

fn interleave_bytes(a: &mut CodeAssembler, channels: usize, unpack: bool) {
    let planes = [esi, ebx, edx, ebp];
    for (i, &plane) in planes[..channels].iter().enumerate() {
        let interleaved = byte_ptr(edi + i as i32);
        let planar = byte_ptr(plane);
        let (src, dst) = if unpack {
            (interleaved, planar)
        } else {
            (planar, interleaved)
        };
        a.mov(al, src).unwrap();
        a.mov(dst, al).unwrap();
        a.inc(plane).unwrap();
    }
}

// spec: A64-OPT-6, A64-OPT-10
#[test]
fn vector_pack_recovers_latch_flags_after_a_strip() {
    let image = Image::loop_body(|a, outer, _| {
        let mut head = a.create_label();
        // The pack's entry recipe uses EAX, which the pack overwrites.
        a.cmp(eax, 0).unwrap();
        a.set_label(&mut head).unwrap();
        interleave_bytes(a, 4, false);
        a.cmp(edi, ecx).unwrap();
        a.lea(edi, dword_ptr(edi + 4)).unwrap();
        a.jb(head).unwrap();
        a.add(ecx, 321).unwrap();
        a.jmp(outer).unwrap();
    });
    let boundary = SPECIAL + HOST_PAGE as u32;
    // The first outer iteration takes one scalar trip before entering the form.
    let mut cpu = initial(OUTPUT - 1);
    cpu.regs[6] = boundary - 50;
    cpu.regs[3] = DATA;
    cpu.regs[2] = DATA + 0x400;
    cpu.regs[5] = DATA + 0x800;
    let data = vector_data(295);
    let mut trial = Trial::new(&image, &cpu, "pack latch flags", &[], |m| {
        m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
        m.map(boundary, HOST_PAGE, 0).unwrap();
        m.write(cpu.regs[6], &data[..50]).unwrap();
        m.write(DATA, &data).unwrap();
    });
    let compiled = crate::jit_map::collect_vectorized(|| assert!(trial.try_install_at(cpu)));
    let &[(head, 16)] = compiled.as_slice() else {
        panic!("expected a 16-lane pack kernel, got {compiled:?}");
    };
    let (outcome, retired) = trial.compare(4096);
    assert!(matches!(outcome, RunOutcome::ReadFault { address, .. } if address == boundary));
    assert_eq!(retired, 1 + 18 + 1 + 15 * 49);
    assert_eq!(trial.live.state.eip, head);
    assert_eq!(trial.live.state.eflags, 0x87);
    assert_eq!(trial.live.native.as_ref().unwrap().vector_regions(), 3);
}

// spec: A64-OPT-10
#[test]
fn vector_interleaves_and_deinterleaves_two_three_and_four_streams() {
    for channels in [2, 3, 4] {
        for unpack in [false, true] {
            let image = interleave_image(channels, unpack);
            let mut cpu = initial(OUTPUT + 59 * channels as u32);
            for (i, r) in [6, 3, 2, 5].into_iter().enumerate() {
                cpu.regs[r] = DATA + 0x400 * i as u32;
            }
            cpu.regs[0] = 0x1234_5600;
            let data = vector_data(0x941b);
            let mut trial = Trial::new(
                &image,
                &cpu,
                format!("{channels} planes, unpack {unpack}"),
                &[],
                |m| {
                    m.write(DATA, &data).unwrap();
                    m.write(OUTPUT, &data[..256]).unwrap();
                },
            );
            vector_install(&mut trial, cpu, 16);
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_region_limits_the_union_of_aliasing_streams() {
    let image = vector_image(1);
    let data = vector_data(123);
    for (gap, entries) in [(3, 5), (49, 3)] {
        let mut cpu = initial(79);
        cpu.regs[7] = DATA + gap;
        let mut trial = Trial::new(&image, &cpu, format!("alias gap {gap}"), &[], |m| {
            m.write(DATA, &data).unwrap();
        });
        vector_install(&mut trial, cpu, 16);
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert_eq!(
            trial.live.native.as_ref().unwrap().vector_regions(),
            entries
        );
    }
}

// spec: A64-OPT-10
#[test]
fn vector_region_stops_at_a_protected_page_on_each_stream() {
    let image = Image::loop_body(|a, head, _| {
        a.test(ecx, ecx).unwrap();
        interleave_body(a, head, 4, false);
    });
    let boundary = SPECIAL + HOST_PAGE as u32;
    let data = vector_data(295);
    let planes = [6, 3, 2, 5];
    for (index, stream) in planes.into_iter().chain([7]).enumerate() {
        let mut cpu = initial(0);
        for (i, r) in planes.into_iter().enumerate() {
            cpu.regs[r] = DATA + 0x300 * i as u32;
        }
        let width = if stream == 7 { 4 } else { 1 };
        cpu.regs[stream] = boundary - 49 * width;
        cpu.regs[1] = cpu.regs[7] + 4 * 79;
        let mut trial = Trial::new(
            &image,
            &cpu,
            format!("protected stream in register {stream}"),
            &[(SPECIAL, HOST_PAGE)],
            |m| {
                m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                m.map(boundary, HOST_PAGE, if stream == 7 { READ } else { 0 })
                    .unwrap();
                m.write(DATA, &data).unwrap();
                m.write(cpu.regs[stream], &data[..49 * width as usize])
                    .unwrap();
            },
        );
        vector_install(&mut trial, cpu.clone(), 16);
        let (outcome, retired) = trial.compare(4096);
        if stream == 7 {
            assert!(
                matches!(outcome, RunOutcome::WriteFault { address, .. } if address == boundary)
            );
            assert_eq!(retired, 3 + 16 * 49);
        } else {
            assert!(
                matches!(outcome, RunOutcome::ReadFault { address, .. } if address == boundary)
            );
            assert_eq!(retired, 2 + 16 * 49 + 3 * index as u64);
        }
        let entries = trial.live.native.as_ref().unwrap().vector_regions();
        assert!(
            (2..=3).contains(&entries),
            "region entry evaluated {entries} times"
        );
    }
}

// spec: A64-OPT-10
#[test]
fn vector_region_walks_backwards_with_an_unsigned_trip_bound() {
    let image = Image::loop_body(|a, head, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.xor(eax, 123).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.sub(esi, 1).unwrap();
        a.sub(edi, 1).unwrap();
        a.cmp(esi, ecx).unwrap();
        a.ja(head).unwrap();
    });
    let mut cpu = initial(DATA + 23);
    cpu.regs[6] = DATA + 0x1000 + 23;
    cpu.regs[7] = DATA + 0x3000 + 17;
    let data = vector_data(918);
    let mut trial = Trial::new(&image, &cpu, "backwards unsigned bound", &[], |m| {
        m.write(DATA + 24, &data).unwrap();
    });
    vector_install(&mut trial, cpu, 16);
    assert_eq!(
        trial.compare(40_000),
        (RunOutcome::ReachedStop, 1 + 7 * 4096)
    );
    assert_eq!(trial.live.native.as_ref().unwrap().vector_regions(), 2);
}

/// Loops over dwords, or bytes for `Offset` and `Delta`, that name their
/// streams by a base and an index. EBX bounds the trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Indexed {
    /// `[esi + ecx * 4]`, counting up.
    Scaled,
    /// The same with two dwords per iteration.
    Unrolled,
    /// `[esi + ecx * 4 - 4]`, counting down to zero.
    Descending,
    /// `[ecx * 4 + constant]`.
    Absolute,
    /// An index scaled by its own instruction.
    Shifted,
    /// `[esi + ecx]`.
    Offset,
    /// One pointer and the distance to the other stream.
    Delta,
    /// Both the base and the index advance.
    Both,
}

impl Indexed {
    const ALL: [Self; 8] = [
        Self::Scaled,
        Self::Unrolled,
        Self::Descending,
        Self::Absolute,
        Self::Shifted,
        Self::Offset,
        Self::Delta,
        Self::Both,
    ];

    fn bytes(self) -> u32 {
        match self {
            Self::Offset | Self::Delta => 1,
            Self::Unrolled => 8,
            _ => 4,
        }
    }

    fn lanes(self) -> u8 {
        if self.bytes() == 1 { 16 } else { 4 }
    }

    fn image(self) -> Image {
        Image::loop_body(|a, head, _| {
            let up = |a: &mut CodeAssembler| {
                a.inc(ecx).unwrap();
                a.cmp(ecx, ebx).unwrap();
                a.jl(head).unwrap();
            };
            let dword = |a: &mut CodeAssembler, from: AsmMemoryOperand, to: AsmMemoryOperand| {
                a.mov(eax, from).unwrap();
                a.xor(eax, 0x1357_9bdf).unwrap();
                a.mov(to, eax).unwrap();
            };
            match self {
                Self::Scaled => {
                    dword(a, dword_ptr(esi + ecx * 4), dword_ptr(edi + ecx * 4));
                    up(a);
                }
                Self::Unrolled => {
                    dword(a, dword_ptr(esi + ecx * 8), dword_ptr(edi + ecx * 8));
                    dword(
                        a,
                        dword_ptr(esi + ecx * 8 + 4),
                        dword_ptr(edi + ecx * 8 + 4),
                    );
                    up(a);
                }
                Self::Descending => {
                    dword(
                        a,
                        dword_ptr(esi + ecx * 4 - 4),
                        dword_ptr(edi + ecx * 4 - 4),
                    );
                    latch(a, head);
                }
                Self::Absolute => {
                    dword(a, dword_ptr(ecx * 4 + DATA), dword_ptr(ecx * 4 + OUTPUT));
                    up(a);
                }
                Self::Shifted => {
                    a.mov(edx, ecx).unwrap();
                    a.shl(edx, 2).unwrap();
                    dword(a, dword_ptr(esi + edx), dword_ptr(edi + edx));
                    up(a);
                }
                Self::Offset => {
                    a.mov(al, byte_ptr(esi + ecx)).unwrap();
                    a.xor(al, 0x5a).unwrap();
                    a.mov(byte_ptr(edi + ecx), al).unwrap();
                    up(a);
                }
                Self::Delta => {
                    a.mov(al, byte_ptr(edi + edx)).unwrap();
                    a.xor(al, 0x5a).unwrap();
                    a.mov(byte_ptr(edi), al).unwrap();
                    a.inc(edi).unwrap();
                    a.cmp(edi, ebx).unwrap();
                    a.jb(head).unwrap();
                }
                Self::Both => {
                    dword(a, dword_ptr(esi + ecx * 2), dword_ptr(edi + ecx * 2));
                    a.add(esi, 2).unwrap();
                    a.add(edi, 2).unwrap();
                    up(a);
                }
            }
        })
    }

    fn state(self, source: u32, output: u32, count: u32) -> CpuState {
        let mut cpu = initial(0);
        cpu.regs[1] = if self == Self::Descending { count } else { 0 };
        cpu.regs[2] = source.wrapping_sub(output);
        cpu.regs[3] = match self {
            Self::Delta => output + count,
            _ => count,
        };
        cpu.regs[6] = source;
        cpu.regs[7] = output;
        cpu
    }
}

// spec: A64-OPT-10
#[test]
fn vector_streams_take_every_indexed_address() {
    let data = vector_data(0x51de);
    for form in Indexed::ALL {
        let image = form.image();
        let lanes = u32::from(form.lanes());
        for count in [1, lanes - 1, lanes, lanes + 1, 3 * lanes + 3, 131] {
            let cpu = form.state(DATA, OUTPUT, count);
            let mut trial = Trial::new(&image, &cpu, format!("{form:?} x{count}"), &[], |m| {
                m.write(DATA, &data).unwrap();
            });
            vector_install(&mut trial, cpu, form.lanes());
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
            trial.compare_epilogue();
            let regions = trial.live.native.as_ref().unwrap().vector_regions();
            assert!(
                (1..=3).contains(&regions),
                "{form:?} x{count}: {regions} region entries"
            );
        }
    }
}

// spec: A64-OPT-10, A64-OPT-6
#[test]
fn vector_indexed_streams_keep_overlap_budget_and_wrapped_bases() {
    let data = vector_data(0xb00c);
    for form in Indexed::ALL {
        let image = form.image();
        if form != Indexed::Absolute {
            for gap in [0, 3, 4, 29, 64] {
                for (source, output) in [(DATA + 64, DATA + 64 + gap), (DATA + 64 + gap, DATA + 64)]
                {
                    let cpu = form.state(source, output, 91);
                    let context = format!("{form:?} from {source:#x} to {output:#x}");
                    let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                        m.write(DATA, &data).unwrap();
                    });
                    vector_install(&mut trial, cpu, form.lanes());
                    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
                }
            }
        }
        for fuel in [40, 97, 98, 99, 100, 101, 102] {
            let cpu = form.state(DATA, OUTPUT, 91);
            let mut trial = Trial::new(&image, &cpu, format!("{form:?} fuel {fuel}"), &[], |m| {
                m.write(DATA, &data).unwrap();
            });
            vector_install(&mut trial, cpu, form.lanes());
            assert_eq!(trial.compare(fuel).0, RunOutcome::Budget);
            trial.same_state();
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
    }
    // A base below its stream: the index carries the sum past 2^32.
    let form = Indexed::Offset;
    let image = form.image();
    let mut cpu = form.state(
        DATA.wrapping_sub(0x8000_0000),
        OUTPUT.wrapping_sub(0x8000_0000),
        0,
    );
    cpu.regs[1] = 0x8000_0000;
    cpu.regs[3] = 0x8000_0000 + 77;
    let mut trial = Trial::new(&image, &cpu, "wrapped base", &[], |m| {
        m.write(DATA, &data).unwrap();
    });
    vector_install(&mut trial, cpu, form.lanes());
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
}

// spec: A64-OPT-10, A64-OPT-6
#[test]
fn vector_indexed_streams_stop_at_a_protected_page() {
    let boundary = SPECIAL + HOST_PAGE as u32;
    let data = vector_data(0xfa57);
    for form in Indexed::ALL {
        if matches!(form, Indexed::Absolute | Indexed::Descending) {
            continue;
        }
        let image = form.image();
        for store in [false, true] {
            let edge = boundary - 49 * form.bytes();
            let (source, output) = if store { (DATA, edge) } else { (edge, OUTPUT) };
            let cpu = form.state(source, output, 80);
            let mut trial = Trial::new(
                &image,
                &cpu,
                format!("{form:?} store {store} at a protected page"),
                &[(SPECIAL, HOST_PAGE)],
                |m| {
                    m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                    m.map(boundary, HOST_PAGE, if store { READ } else { 0 })
                        .unwrap();
                    m.write(DATA, &data).unwrap();
                    m.write(edge, &data[..49 * form.bytes() as usize]).unwrap();
                },
            );
            vector_install(&mut trial, cpu, form.lanes());
            let outcome = trial.compare(4096).0;
            assert!(
                matches!(outcome, RunOutcome::WriteFault { address, .. } if store && address == boundary)
                    || matches!(outcome, RunOutcome::ReadFault { address, .. } if !store && address == boundary),
                "{form:?} store {store}: {outcome:?}"
            );
            assert!(
                trial.live.native.as_ref().unwrap().vector_regions() > 0,
                "{form:?} store {store} never reached a batch"
            );
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_conditional_loads_need_contiguous_qwords() {
    let mut data = vector_data(0x3a5c);
    for at in (0x800..data.len()).step_by(4) {
        data[at..at + 4].copy_from_slice(&(at as u32 >> 2 & 1).to_le_bytes());
    }
    // A separate dword mask, one qword of two, a dword of a wider row, and
    // a load that never moves.
    for form in 0..4 {
        let image = Image::loop_body(|a, head, _| {
            let mut skip = a.create_label();
            match form {
                0 => {
                    a.mov(eax, dword_ptr(ebx + ecx * 4)).unwrap();
                    a.movq(mm0, qword_ptr(esi + ecx * 8)).unwrap();
                }
                1 => {
                    a.mov(eax, dword_ptr(esi + ecx * 8)).unwrap();
                    a.movq(mm0, qword_ptr(esi + ecx * 8)).unwrap();
                    a.lea(esi, dword_ptr(esi + 8)).unwrap();
                }
                2 => {
                    a.mov(eax, dword_ptr(ebx + ecx * 8)).unwrap();
                    a.movq(mm0, qword_ptr(esi + ecx * 8)).unwrap();
                }
                _ => {
                    a.mov(eax, dword_ptr(ebx)).unwrap();
                    a.movq(mm0, qword_ptr(esi + ecx * 8)).unwrap();
                }
            }
            a.and(eax, 1).unwrap();
            a.test(eax, eax).unwrap();
            a.je(skip).unwrap();
            a.movq(qword_ptr(edi + ecx * 8), mm0).unwrap();
            a.set_label(&mut skip).unwrap();
            a.inc(ecx).unwrap();
            a.cmp(ecx, edx).unwrap();
            a.jb(head).unwrap();
        });
        let mut cpu = initial(0);
        cpu.regs[2] = 120;
        cpu.regs[3] = DATA + 0x804;
        let mut trial = Trial::new(&image, &cpu, format!("conditional load {form}"), &[], |m| {
            m.write(DATA, &data).unwrap();
        });
        assert!(trial.try_install_at(cpu));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }
}

/// Maps one file, writable and coherent, at both addresses.
#[cfg(native)]
fn map_two_views(memory: &mut Memory, first: u32, second: u32) {
    use adv_cpu_core::shared_memory::SharedAllocation;
    use std::os::fd::AsFd;
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("adv-two-views-{}-{id}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(HOST_PAGE as u64).unwrap();
    for at in [first, second] {
        let storage = SharedAllocation::map_file(file.as_fd(), 0, HOST_PAGE, true).unwrap();
        memory
            .map_shared_file(at, HOST_PAGE, storage, READ | WRITE, true)
            .unwrap();
    }
}

/// `rep movs` or `rep stos` of one width, between flags that must survive.
fn repeat_image(copy: bool, width: u32, down: bool) -> Image {
    Image::loop_body(|a, _, _| {
        a.cmp(ebx, edx).unwrap();
        if down {
            a.std().unwrap();
        }
        match (copy, width) {
            (true, 1) => a.rep().movsb(),
            (true, 2) => a.rep().movsw(),
            (true, _) => a.rep().movsd(),
            (_, 1) => a.rep().stosb(),
            (_, 2) => a.rep().stosw(),
            _ => a.rep().stosd(),
        }
        .unwrap();
        a.setb(bl).unwrap();
        a.cld().unwrap();
    })
}

fn repeat_state(count: u32, source: u32, output: u32) -> CpuState {
    let mut cpu = initial(count);
    cpu.regs[0] = 0xa1b2_c3d4;
    cpu.regs[2] = 7;
    cpu.regs[6] = source;
    cpu.regs[7] = output;
    cpu
}

// spec: A64-TR-10, A64-MEM-5
#[test]
fn repeated_moves_and_stores_match_at_every_length_distance_and_budget() {
    let data = vector_data(0x57a5);
    let check = |copy, width: u32, down, cpu: &CpuState, fuel: Option<u64>| {
        let image = repeat_image(copy, width, down);
        let context = format!(
            "copy {copy} width {width} down {down} count {} from {:#x} to {:#x} fuel {fuel:?}",
            cpu.regs[1], cpu.regs[6], cpu.regs[7]
        );
        let mut trial = Trial::new(&image, cpu, context, &[], |m| {
            m.write(DATA, &data).unwrap();
        });
        if let Some(fuel) = fuel {
            assert_eq!(trial.compare(fuel).0, RunOutcome::Budget);
            trial.same_state();
        }
        assert_eq!(trial.compare(20_000).0, RunOutcome::ReachedStop);
    };
    let middle = DATA + 0x800;
    for copy in [false, true] {
        for width in [1, 2, 4] {
            for bytes in [0, 4, 28, 32, 36, 64, 68, 80, 128, 132, 200, 772] {
                for odd in [0, 1] {
                    let cpu = repeat_state(bytes / width + odd, DATA + 5, OUTPUT + 0xe83);
                    check(copy, width, false, &cpu, None);
                }
            }
            for fuel in [1, 3, 9, 17, 18, 40, 66, 67, 68, 130] {
                let cpu = repeat_state(150, DATA + 5, OUTPUT + 0xe83);
                check(copy, width, false, &cpu, Some(fuel));
            }
            let cpu = repeat_state(90, middle, OUTPUT + 0x800);
            check(copy, width, true, &cpu, None);
        }
    }
    // Overlaps on either side, and the same offset in another page.
    for distance in [
        0, 1, 4, 15, 16, 17, 31, 32, 48, 63, 64, 65, 128, 4032, 4033, 4096,
    ] {
        for (source, output) in [(middle, middle + distance), (middle + distance, middle)] {
            for width in [1, 4] {
                let cpu = repeat_state(500 / width, source, output);
                check(true, width, false, &cpu, None);
            }
        }
    }
}

// spec: A64-TR-10, A64-MEM-5
#[test]
fn repeated_moves_and_stores_stop_at_the_exact_faulting_element() {
    let data = vector_data(0xfa11);
    let boundary = SPECIAL + HOST_PAGE as u32;
    for (copy, store) in [(false, true), (true, true), (true, false)] {
        for width in [1, 4] {
            for ahead in [0, 1, 2, 15, 16, 24, 32, 63, 64, 65, 100, 200] {
                let edge = boundary - ahead;
                let (source, output) = if store { (DATA, edge) } else { (edge, OUTPUT) };
                let cpu = repeat_state(400 / width, source, output);
                let image = repeat_image(copy, width, false);
                let context = format!("copy {copy} store {store} width {width} ahead {ahead}");
                let mut trial = Trial::new(&image, &cpu, context, &[(SPECIAL, HOST_PAGE)], |m| {
                    m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                    m.map(boundary, HOST_PAGE, if store { READ } else { 0 })
                        .unwrap();
                    m.write(DATA, &data).unwrap();
                    m.write(edge, &data[..ahead as usize]).unwrap();
                });
                let outcome = trial.live.run(trial.stop, 4096).unwrap();
                assert_eq!(outcome, trial.reference.run(trial.stop, 4096).unwrap());
                assert!(
                    matches!(
                        outcome,
                        RunOutcome::WriteFault { .. } | RunOutcome::ReadFault { .. }
                    ),
                    "{outcome:?}"
                );
                trial.same_state();
                assert_eq!(trial.live.state.fuel, trial.reference.state.fuel);
                trial.same_position_and_memory(0, true);
            }
        }
    }
}

/// The faulting block of an overlapping copy must still have its source.
// spec: A64-TR-10, A64-MEM-5
#[test]
fn a_repeated_move_down_onto_its_source_faults_with_the_source_intact() {
    let data = vector_data(0xd0e1);
    let boundary = SPECIAL + HOST_PAGE as u32;
    for distance in [1, 8, 16, 33, 63, 64] {
        for ahead in [16, 32, 40, 48, 96, 100] {
            let output = boundary - ahead;
            let cpu = repeat_state(300, output + distance, output);
            let image = repeat_image(true, 1, false);
            let context = format!("down by {distance}, fault after {ahead}");
            let mut trial = Trial::new(&image, &cpu, context, &[(SPECIAL, HOST_PAGE)], |m| {
                m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
                m.write(output, &data[..600]).unwrap();
                m.protect(boundary, HOST_PAGE, READ).unwrap();
            });
            let outcome = trial.live.run(trial.stop, 4096).unwrap();
            assert_eq!(outcome, trial.reference.run(trial.stop, 4096).unwrap());
            assert!(matches!(outcome, RunOutcome::WriteFault { .. }));
            trial.same_state();
            trial.same_position_and_memory(0, true);
        }
    }
}

/// An interrupt can land right after the interpreter's one element, so a
/// block that faulted may not have written any further.
// spec: A64-TR-10, A64-MEM-5
#[test]
fn a_faulting_repeat_writes_only_the_elements_it_counts() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    struct Interrupt(Arc<AtomicU32>);
    impl adv_cpu_core::trap::ExecutionTrap for Interrupt {
        fn required_redirect(&self, _: u32) -> Option<(u32, &[u8])> {
            self.0
                .fetch_or(adv_sync::pending::INTERRUPT, Ordering::Release);
            None
        }
        fn call(&mut self, _: &mut CpuState, _: &mut Memory, _: u32) -> Result<bool, String> {
            unreachable!()
        }
    }
    let data = [0xd4; 256];
    let boundary = SPECIAL + HOST_PAGE as u32;
    let far = OUTPUT + 0x100;
    for (copy, store) in [(false, true), (true, true), (true, false)] {
        for width in [1, 2, 4] {
            for ahead in [1, 8, 16, 32, 40, 64, 72, 100, 200] {
                let edge = boundary - ahead;
                let (source, output) = if store { (DATA, edge) } else { (edge, far) };
                let mut cpu = repeat_state(256 / width, source, output);
                cpu.regs[0] = 0xd4d4_d4d4;
                let image = repeat_image(copy, width, false);
                let context = format!("copy {copy} store {store} width {width} ahead {ahead}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                    m.map(boundary, HOST_PAGE, if store { READ } else { 0 })
                        .unwrap();
                    m.write(DATA, &data).unwrap();
                    if !store {
                        m.write(edge, &data[..ahead as usize]).unwrap();
                    }
                });
                let mut trap = Interrupt(Arc::new(AtomicU32::new(0)));
                trial.live.set_host_interrupt_flag(trap.0.clone());
                let outcome = trial
                    .live
                    .run_with_traps(trial.stop, 4096, &mut trap, false)
                    .unwrap();
                let counted = trial.live.state.regs[7] - output;
                if !store && ahead == 32 {
                    // The first block faults on its source.
                    assert_eq!((outcome, counted), (RunOutcome::Interrupted, width));
                }
                let room = if store { ahead } else { 256 };
                let written = trial.live.memory.read_data(output, room as usize).unwrap();
                let written = written.iter().filter(|&&byte| byte == 0xd4).count();
                assert_eq!(written, counted as usize, "{}", trial.context);
            }
        }
    }
}

// spec: A64-TR-10
#[test]
fn repeats_stop_at_the_budget_and_wrap_at_the_end_of_the_space() {
    let data = vector_data(0x4a11);
    let last = 0u32.wrapping_sub(HOST_PAGE as u32);
    for copy in [false, true] {
        for width in [1, 2, 4] {
            let image = repeat_image(copy, width, false);
            for fuel in [18, 34, 65, 66, 67, 130] {
                let cpu = repeat_state(u32::MAX, DATA + 5, OUTPUT + 0xe83);
                let mut trial = Trial::new(&image, &cpu, "largest count", &[], |m| {
                    m.write(DATA, &data).unwrap();
                });
                assert_eq!(trial.compare(fuel).0, RunOutcome::Budget);
                trial.same_state();
            }
            // A compact window ends at 2 GiB instead.
            if adv_cpu_core::virtual_memory::GuestWindow::compact() {
                continue;
            }
            // A wider element across the end would fault.
            for before in [32, 64, 64 + width, 100] {
                let edge = 0u32.wrapping_sub(before);
                for (source, output) in [(DATA, edge), (edge, OUTPUT + 0x200)] {
                    let cpu = repeat_state(200 / width, source, output);
                    let context = format!("wrap copy {copy} width {width} before {before}");
                    let extra = [(last, HOST_PAGE), (0, HOST_PAGE)];
                    let mut trial =
                        Trial::new_window(0, 1 << 32, &image, &cpu, context, &extra, |m| {
                            for (at, len) in extra {
                                m.map(at, len, READ | WRITE).unwrap();
                            }
                            m.write(DATA, &data).unwrap();
                            m.write(last + 0x2000, &data[..0x1000]).unwrap();
                        });
                    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
                }
            }
        }
    }
}

/// A repeated SCAS or CMPS of one width, then its flags in EDX.
fn scan_image(pair: bool, width: u32, until_equal: bool, down: bool) -> Image {
    Image::loop_body(|a, _, _| {
        a.cmp(ebx, edx).unwrap();
        if down {
            a.std().unwrap();
        }
        let a = if until_equal { a.repne() } else { a.repe() };
        match (pair, width) {
            (true, 1) => a.cmpsb(),
            (true, 2) => a.cmpsw(),
            (true, _) => a.cmpsd(),
            (_, 1) => a.scasb(),
            (_, 2) => a.scasw(),
            _ => a.scasd(),
        }
        .unwrap();
        a.lahf().unwrap();
        a.seto(dl).unwrap();
        a.cld().unwrap();
    })
}

/// Memory in which the repeat goes on for `run` elements and then ends.
/// The elements beyond alternate, so a scan that overshoots goes astray.
fn scan_data(pair: bool, width: u32, until_equal: bool, run: u32) -> (Vec<u8>, Vec<u8>) {
    let left = vector_data(0x5ca9);
    let left: Vec<u8> = left.iter().map(|&byte| byte & 0x7f).collect();
    let mut right = left.clone();
    for (n, element) in right.chunks_exact_mut(width as usize).enumerate() {
        let equal = (n as u32 >= run && (n as u32 - run).is_multiple_of(2)) == until_equal;
        if !pair {
            let wanted = 0xa1b2_c3d4u32.to_le_bytes();
            element.copy_from_slice(&wanted[..width as usize]);
        }
        if !equal {
            *element.last_mut().unwrap() ^= 0x80;
        }
    }
    (left, right)
}

// spec: A64-TR-11, A64-MEM-5
#[test]
fn repeated_compares_match_at_every_length_position_and_budget() {
    for (pair, until_equal) in [(false, true), (true, false), (false, false), (true, true)] {
        for width in [1, 2, 4] {
            for run in [0, 1, 3, 7, 15, 16, 17, 31, 47, 100, 300] {
                let (left, right) = scan_data(pair, width, until_equal, run);
                let near = [run.max(1) - 1, run, run + 1, 16, 32, 33, u32::MAX];
                for count in near {
                    for (at, fuel) in [(3, None), (0xff5, None), (3, Some(20)), (3, Some(36))] {
                        let cpu = repeat_state(count, DATA + 7, OUTPUT + at);
                        let image = scan_image(pair, width, until_equal, false);
                        let context = format!(
                            "pair {pair} width {width} until equal {until_equal} \
                             run {run} count {count} at {at:#x} fuel {fuel:?}"
                        );
                        let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                            m.write(DATA + 7, &left[..0xe00]).unwrap();
                            m.write(OUTPUT + at, &right[..0xe00]).unwrap();
                        });
                        if let Some(fuel) = fuel {
                            trial.compare(fuel);
                            trial.same_state();
                        }
                        assert_eq!(trial.compare(9000).0, RunOutcome::ReachedStop);
                    }
                }
            }
            let (left, right) = scan_data(pair, width, until_equal, 0);
            let cpu = repeat_state(60, DATA + 0x400, OUTPUT + 0x400);
            let image = scan_image(pair, width, until_equal, true);
            let mut trial = Trial::new(&image, &cpu, "backward", &[], |m| {
                m.write(DATA, &left[..0x800]).unwrap();
                m.write(OUTPUT, &right[..0x800]).unwrap();
            });
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
    }
}

/// Either pointer may end at an inaccessible page: a repeat that ends
/// before it takes no fault, and one that does not stops at the exact element.
// spec: A64-TR-11, A64-MEM-5
#[cfg(native)]
#[test]
fn repeated_compares_read_no_page_their_elements_do_not() {
    let boundary = SPECIAL + HOST_PAGE as u32;
    for (pair, until_equal) in [(false, true), (true, false)] {
        for source in [false, true] {
            if source && !pair {
                continue;
            }
            for run in [0, 1, 5, 14, 15, 16, 17, 40, 63, 90] {
                for missing in [false, true] {
                    let (left, right) = scan_data(pair, 1, until_equal, run);
                    // With `missing`, the end lies in the next page.
                    let size = run + u32::from(!missing);
                    if size == 0 {
                        continue;
                    }
                    let edge = boundary - size;
                    let (from, to) = if source {
                        (edge, OUTPUT + 9)
                    } else {
                        (DATA + 5, edge)
                    };
                    let cpu = repeat_state(u32::MAX, from, to);
                    let image = scan_image(pair, 1, until_equal, false);
                    let context = format!("pair {pair} source {source} run {run} {missing}");
                    let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                        m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                        let fit = |at: u32| if at == edge { size as usize } else { 0x200 };
                        m.write(from, &left[..fit(from)]).unwrap();
                        m.write(to, &right[..fit(to)]).unwrap();
                    });
                    let outcome = trial.live.run(trial.stop, 4096).unwrap();
                    assert_eq!(outcome, trial.reference.run(trial.stop, 4096).unwrap());
                    let faulted = matches!(outcome, RunOutcome::ReadFault { .. });
                    assert_eq!(faulted, missing, "{}: {outcome:?}", trial.context);
                    trial.same_state();
                    assert_eq!(trial.live.state.fuel, trial.reference.state.fuel);
                    let native = trial.live.native.as_ref().unwrap();
                    assert_eq!(native.unchecked_faults != 0, missing, "{}", trial.context);
                }
            }
        }
    }
}

/// The upper 2 GiB fault as in the interpreter. A window that holds its
/// alias there still opens the pages whose lower counterpart is committed.
// spec: IOS-MEM-1, A64-MEM-5
#[cfg(native)]
#[test]
fn a_compact_window_faults_above_the_guest_space() {
    use adv_cpu_core::virtual_memory::GuestWindow;
    use std::sync::Arc;
    let forms: [fn(&mut CodeAssembler); 7] = [
        |a| a.mov(eax, dword_ptr(edi)).unwrap(),
        |a| a.mov(byte_ptr(edi + 9), al).unwrap(),
        |a| a.movups(xmm1, xmmword_ptr(edi)).unwrap(),
        |a| a.fstp(qword_ptr(edi)).unwrap(),
        |a| a.rep().stosb().unwrap(),
        |a| a.repne().scasb().unwrap(),
        |a| {
            a.mov(esp, edi).unwrap();
            a.push(eax).unwrap();
        },
    ];
    let window = |tight| {
        if tight {
            GuestWindow::new_tight()
        } else {
            GuestWindow::with_layout(true)
        }
        .unwrap()
    };
    // The whole suite may run in the tight layout.
    let apart = !window(false).tight();
    for tight in [false, true] {
        for high in [
            0xffff_ff00,
            0x8000_0100,
            0x8000_0000 + SPECIAL,
            0x8000_0000 + DATA + 64,
        ] {
            if (tight || !apart) && high == 0x8000_0000 + DATA + 64 {
                continue;
            }
            for (n, form) in forms.iter().enumerate() {
                let image = Image::loop_body(|a, _, _| form(a));
                let make = |translated| {
                    let window = Arc::new(window(tight));
                    let mut memory = Memory::window_in(window, 0, 1 << 31, HOST_PAGE).unwrap();
                    for at in [CODE, DATA] {
                        memory.map(at, HOST_PAGE, READ | WRITE).unwrap();
                    }
                    memory.write(CODE, &image.code).unwrap();
                    memory.protect(CODE, HOST_PAGE, READ | EXEC).unwrap();
                    let mut cpu = Executor::create(memory, translated).unwrap();
                    cpu.state = repeat_state(100, DATA, high);
                    if let Some(native) = &mut cpu.native {
                        native.first_visits = false;
                    }
                    cpu
                };
                let (mut live, mut reference) = (make(true), make(false));
                let context = format!("tight {tight} form {n} at {high:#x}");
                let outcome = live.run(image.stop, 1000).unwrap();
                assert_eq!(
                    outcome,
                    reference.run(image.stop, 1000).unwrap(),
                    "{context}"
                );
                assert!(
                    matches!(
                        outcome,
                        RunOutcome::ReadFault { .. } | RunOutcome::WriteFault { .. }
                    ),
                    "{context}: {outcome:?}"
                );
                assert_eq!(live.state.regs, reference.state.regs, "{context}");
                assert!(live.stats.native_entries > 0, "{context}");
            }
        }
    }
}

// spec: A64-TR-10, A64-MEM-13
#[cfg(native)]
#[test]
fn repeated_moves_between_two_views_of_a_file_keep_element_order() {
    let second = SPECIAL + HOST_PAGE as u32 * 6;
    let data = vector_data(0x2f11);
    for distance in [0, 1, 4, 15, 16, 33, 63, 64, 100, 4095] {
        for swap in [false, true] {
            let (mut source, mut output) = (SPECIAL + 64, second + 64 + distance);
            if swap {
                std::mem::swap(&mut source, &mut output);
            }
            let cpu = repeat_state(500, source, output);
            let image = repeat_image(true, 1, false);
            let context = format!("views {distance} apart, swapped {swap}");
            let mut trial = Trial::new(&image, &cpu, context, &[(SPECIAL, HOST_PAGE)], |m| {
                map_two_views(m, SPECIAL, second);
                m.write(SPECIAL, &data).unwrap();
            });
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
    }
}

// spec: A64-OPT-5, A64-MEM-13
#[cfg(native)]
#[test]
fn a_load_never_passes_a_store_through_another_view_of_its_file() {
    let second = SPECIAL + HOST_PAGE as u32 * 6;
    let view = |form: usize| {
        Image::loop_body(|a, head, _| {
            match form {
                // The distance is a displacement, or found by the optimizer.
                0 => {
                    a.mov(dword_ptr(esi), ecx).unwrap();
                    a.mov(eax, dword_ptr(esi - (second - SPECIAL) as i32))
                        .unwrap();
                }
                1 => {
                    a.xor(esi, edx).unwrap();
                    a.mov(dword_ptr(esi), ecx).unwrap();
                    a.mov(ebx, esi).unwrap();
                    a.sub(ebx, (second - SPECIAL) as i32).unwrap();
                    a.mov(eax, dword_ptr(ebx)).unwrap();
                }
                // A copy onto its own source through the other view.
                _ => {
                    a.mov(eax, dword_ptr(esi - (second - SPECIAL) as i32))
                        .unwrap();
                    a.add(eax, ecx).unwrap();
                    a.mov(dword_ptr(esi + 4), eax).unwrap();
                }
            }
            a.add(esi, 4).unwrap();
            latch(a, head);
        })
    };
    for form in 0..3 {
        let image = view(form);
        let mut cpu = initial(40);
        cpu.regs[6] = second;
        let mut trial = Trial::new(
            &image,
            &cpu,
            format!("shared view {form}"),
            &[(SPECIAL, HOST_PAGE)],
            |m| {
                map_two_views(m, SPECIAL, second);
            },
        );
        assert!(trial.try_install_at(cpu));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }
}

// spec: A64-OPT-10, A64-OPT-6
#[test]
fn a_float_strip_leaves_exact_state_where_validation_fails() {
    for form in 0..4 {
        let image = Image::loop_body(|a, head, _| {
            a.fld(dword_ptr(esi)).unwrap();
            a.fmul_2(st0, st2).unwrap();
            a.fadd_2(st0, st1).unwrap();
            a.fstp(dword_ptr(edi)).unwrap();
            if form != 0 {
                a.mov(eax, dword_ptr(esi)).unwrap();
            }
            if form == 2 {
                a.add(eax, edx).unwrap();
            }
            if form == 3 {
                a.xor(eax, edx).unwrap();
            }
            a.lea(esi, dword_ptr(esi + 4)).unwrap();
            a.lea(edi, dword_ptr(edi + 4)).unwrap();
            latch(a, head);
            a.fldz().unwrap();
            a.fstp(st0).unwrap();
        });
        let per_iteration = if form < 2 { 8 + form } else { 10 };
        for bad in [8, 9, 12, 21] {
            // Stop at each instruction of the refused iteration and the next.
            let start = u64::from(bad * per_iteration);
            for fuel in start..start + 2 * u64::from(per_iteration) {
                let mut cpu = initial(40);
                cpu.regs[2] = 0x9000_0000;
                cpu.x87.control = 0x003f;
                cpu.x87.status = 0x20;
                for x in [1.25, 0.5] {
                    cpu.x87.push(adv_cpu_core::floating::fast::extended(x));
                }
                let context = format!("float strip {form}, denormal at {bad}, fuel {fuel}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    for i in 0..40u32 {
                        let x = if i == bad {
                            1
                        } else {
                            (1.25 + i as f32).to_bits()
                        };
                        m.write(DATA + i * 4, &x.to_le_bytes()).unwrap();
                    }
                });
                assert!(trial.try_install_at(cpu));
                assert_eq!(trial.compare(fuel).0, RunOutcome::Budget);
                for cpu in [&mut trial.live.state, &mut trial.reference.state] {
                    cpu.settle_flags();
                }
                let (live, reference) = (&trial.live.state, &trial.reference.state);
                let context = &trial.context;
                assert_eq!(live.regs, reference.regs, "{context}");
                assert_eq!(live.eflags, reference.eflags, "{context}");
                assert_eq!(live.x87.status, reference.x87.status, "{context}");
                assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
                if form < 2 {
                    assert!(trial.live.native.as_ref().unwrap().vector_strips() > 0);
                }
            }
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_mmx_copies_compute_a_clamped_carry() {
    for (form, signed) in [(0, false), (1, false), (0, true), (1, true)] {
        let image = Image::loop_body(|a, head, _| {
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.movd(eax, mm0).unwrap();
            a.cmp(eax, ebx).unwrap();
            match (form, signed) {
                (0, false) => a.cmovb(eax, ebx),
                (_, false) => a.cmova(eax, ebx),
                (0, true) => a.cmovl(eax, ebx),
                _ => a.cmovg(eax, ebx),
            }
            .unwrap();
            a.add(eax, edx).unwrap();
            a.movq(qword_ptr(edi), mm0).unwrap();
            a.lea(esi, dword_ptr(esi + 8)).unwrap();
            a.lea(edi, dword_ptr(edi + 8)).unwrap();
            latch(a, head);
        });
        let mut cpu = initial(53);
        cpu.regs[2] = 0x9000_0000;
        cpu.regs[3] = 0x4000_0000;
        let mut trial = Trial::new(&image, &cpu, format!("clamp {form} {signed}"), &[], |m| {
            m.write(DATA, &vector_data(99)).unwrap();
        });
        vector_install(&mut trial, cpu, 2);
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }
}

/// Loops whose latch keeps the carry of an operation on the stream.
fn carry_loop(form: usize) -> (Image, u8, i32) {
    let (lanes, step) = [
        (16, 1),
        (16, 1),
        (16, -1),
        (16, 1),
        (8, 2),
        (4, 4),
        (16, 1),
        (4, 4),
    ][form];
    let image = Image::loop_body(|a, head, _| {
        match form {
            0 | 2 => {
                a.mov(al, byte_ptr(esi)).unwrap();
                a.add(al, 0x5a).unwrap();
                a.mov(byte_ptr(edi), al).unwrap();
            }
            1 => {
                a.mov(al, byte_ptr(esi)).unwrap();
                a.sub(al, dl).unwrap();
                a.mov(byte_ptr(edi), al).unwrap();
            }
            3 => {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.shr(eax, 3).unwrap();
                a.mov(byte_ptr(edi), al).unwrap();
            }
            4 => {
                a.mov(ax, word_ptr(esi)).unwrap();
                a.add(ax, dx).unwrap();
                a.mov(word_ptr(edi), ax).unwrap();
            }
            5 => {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.add(eax, edx).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
            }
            6 => {
                a.mov(al, byte_ptr(esi)).unwrap();
                a.xor(al, 0x5a).unwrap();
                a.mov(byte_ptr(edi), al).unwrap();
            }
            // The store precedes the operation that sets the carry.
            _ => {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
                a.add(eax, edx).unwrap();
            }
        }
        match step {
            1 => {
                a.inc(esi).unwrap();
                a.inc(edi).unwrap();
            }
            -1 => {
                a.dec(esi).unwrap();
                a.dec(edi).unwrap();
            }
            _ => {
                a.lea(esi, dword_ptr(esi + step)).unwrap();
                a.lea(edi, dword_ptr(edi + step)).unwrap();
            }
        }
        latch(a, head);
    });
    (image, lanes, step)
}

// spec: A64-OPT-10, A64-OPT-6
#[test]
fn vector_streams_keep_the_carry_a_step_preserves() {
    let data = vector_data(0xca44);
    for form in 0..8 {
        let (image, lanes, step) = carry_loop(form);
        let state = |count: u32| {
            let mut cpu = initial(count);
            cpu.regs[2] = 0x8765_43c7;
            if step < 0 {
                cpu.regs[6] += 255;
                cpu.regs[7] += 255;
            }
            cpu
        };
        let wide = u32::from(lanes);
        for count in [1, wide, wide + 1, 2 * wide + 1, 131] {
            let cpu = state(count);
            let mut trial = Trial::new(&image, &cpu, format!("carry {form} x{count}"), &[], |m| {
                m.write(DATA, &data).unwrap();
            });
            vector_install(&mut trial, cpu, lanes);
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
            trial.compare_epilogue();
            let regions = trial.live.native.as_ref().unwrap().vector_regions();
            assert!(
                (1..=3).contains(&regions),
                "form {form} x{count}: {regions}"
            );
        }
        // Every position of one iteration, just after whole batches.
        for fuel in 200..216 {
            let cpu = state(131);
            let mut trial = Trial::new(&image, &cpu, format!("carry {form} at {fuel}"), &[], |m| {
                m.write(DATA, &data).unwrap();
            });
            vector_install(&mut trial, cpu, lanes);
            assert_eq!(trial.compare(fuel).0, RunOutcome::Budget);
            trial.same_state();
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
        if step < 0 {
            continue;
        }
        let boundary = SPECIAL + HOST_PAGE as u32;
        for ahead in [2 * wide, 2 * wide + 1, 3 * wide - 1] {
            for store in [false, true] {
                let edge = boundary - ahead * step as u32;
                let mut cpu = state(80);
                cpu.regs[if store { 7 } else { 6 }] = edge;
                let context = format!("carry {form}, fault after {ahead}, store {store}");
                let mut trial = Trial::new(&image, &cpu, context, &[(SPECIAL, HOST_PAGE)], |m| {
                    m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
                    m.map(boundary, HOST_PAGE, if store { READ } else { 0 })
                        .unwrap();
                    m.write(DATA, &data).unwrap();
                    m.write(edge, &data[..(ahead * step as u32) as usize])
                        .unwrap();
                });
                vector_install(&mut trial, cpu, lanes);
                let outcome = trial.compare(4096).0;
                assert!(
                    matches!(
                        outcome,
                        RunOutcome::WriteFault { .. } | RunOutcome::ReadFault { .. }
                    ),
                    "{outcome:?}"
                );
                trial.same_state();
            }
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_indexed_aligned_streams_check_the_whole_sum() {
    let image = Image::loop_body(|a, head, _| {
        a.movdqa(xmm0, xmmword_ptr(esi + ecx)).unwrap();
        a.paddusb(xmm0, xmm1).unwrap();
        a.movdqa(xmmword_ptr(edi + ecx), xmm0).unwrap();
        a.add(ecx, 16).unwrap();
        a.cmp(ecx, ebx).unwrap();
        a.jl(head).unwrap();
    });
    for (base, index, aligned) in [(0, 0, true), (8, 8, true), (8, 0, false)] {
        let mut cpu = initial(index);
        cpu.regs[3] = 16 * 40;
        cpu.regs[6] = DATA + base;
        cpu.regs[7] = OUTPUT + base;
        cpu.xmm[1] = [77; 16];
        let mut trial = Trial::new(
            &image,
            &cpu,
            format!("base {base} index {index}"),
            &[],
            |m| {
                m.write(DATA, &vector_data(41)).unwrap();
            },
        );
        vector_install(&mut trial, cpu, 2);
        if aligned {
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
            assert!(trial.live.native.as_ref().unwrap().vector_regions() <= 3);
        } else {
            let outcome = trial.live.run(trial.stop, 4096).unwrap();
            assert!(matches!(outcome, RunOutcome::Trap { vector: 13, .. }));
            assert_eq!(outcome, trial.reference.run(trial.stop, 4096).unwrap());
            trial.same_state();
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_region_stops_at_watched_and_checked_pages() {
    let image = vector_image(1);
    let boundary = SPECIAL + HOST_PAGE as u32;
    let data = vector_data(473);
    for watched in [true, false] {
        let count = if watched {
            49 + PAGE_SIZE as u32 + 127
        } else {
            71
        };
        let mut cpu = initial(count);
        cpu.regs[6] = boundary - 49;
        let mut trial = Trial::new(&image, &cpu, format!("watched page {watched}"), &[], |m| {
            m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
            if watched {
                m.map(boundary, HOST_PAGE, READ | WRITE).unwrap();
            } else {
                m.map_shared_audio(boundary, PAGE_SIZE).unwrap();
            }
            m.write(cpu.regs[6], &data[..(count as usize).min(data.len())])
                .unwrap();
            if watched {
                m.watch_code(boundary, 1);
                m.write(boundary + PAGE_SIZE as u32, &data[..127]).unwrap();
            }
        });
        vector_install(&mut trial, cpu.clone(), 16);
        assert_eq!(trial.compare(60_000).0, RunOutcome::ReachedStop);
        let entries = trial.live.native.as_ref().unwrap().vector_regions();
        if watched {
            // The watched page runs scalar. The plain pages on either side
            // use batches, including when the scalar strip leaves that page.
            let watched_strips = (PAGE_SIZE / 16) as u64;
            let all_strips = u64::from(count.div_ceil(16));
            assert!(
                (watched_strips..all_strips).contains(&entries),
                "region entry evaluated {entries} times"
            );
        } else {
            assert!(entries >= 3, "region entry evaluated {entries} times");
        }
    }
}

// spec: A64-OPT-6, A64-OPT-10
#[test]
fn vector_region_charges_countdown_at_and_after_batch_boundaries() {
    let image = vector_image(1);
    let data = vector_data(456);
    for iterations in [33, 34] {
        let fuel = 2 + 13 * iterations;
        let cpu = initial(71);
        let mut trial = Trial::new(&image, &cpu, format!("countdown {fuel}"), &[], |m| {
            m.write(DATA, &data).unwrap();
        });
        vector_install(&mut trial, cpu, 16);
        assert_eq!(trial.compare(fuel), (RunOutcome::Budget, fuel));
        assert_eq!(trial.live.state.eip, image.head);
        trial.same_state();
        assert_eq!(trial.live.native.as_ref().unwrap().vector_regions(), 2);
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        trial.compare_epilogue();
    }
}

// spec: A64-OPT-10
#[test]
fn vector_clamps_via_cmov_or_a_pure_branch() {
    for branch in [false, true] {
        let image = Image::loop_body(|a, head, _| {
            a.movsx(eax, word_ptr(esi)).unwrap();
            a.add(eax, 129).unwrap();
            a.cmp(eax, edx).unwrap();
            if branch {
                let mut join = a.create_label();
                a.jle(join).unwrap();
                a.mov(eax, edx).unwrap();
                a.set_label(&mut join).unwrap();
            } else {
                a.cmovg(eax, edx).unwrap();
            }
            a.mov(word_ptr(edi), ax).unwrap();
            a.add(esi, 2).unwrap();
            a.add(edi, 2).unwrap();
            latch(a, head);
        });
        let mut cpu = initial(79);
        cpu.regs[2] = 1333;
        let data = vector_data(789);
        let mut trial = Trial::new(&image, &cpu, format!("branch clamp {branch}"), &[], |m| {
            m.write(DATA, &data).unwrap();
        });
        vector_install(&mut trial, cpu, 4);
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }
}

// spec: A64-OPT-10
#[test]
fn vector_packs_four_dword_results_without_crossing_byte_lanes() {
    let image = Image::loop_body(|a, head, _| {
        a.movd(mm3, dword_ptr(esi)).unwrap();
        a.movd(mm2, dword_ptr(esi + 512)).unwrap();
        a.paddusb(mm3, mm2).unwrap();
        a.movd(dword_ptr(edi), mm3).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
    });
    let cpu = initial(79);
    let mut trial = Trial::new(&image, &cpu, "packed dwords", &[], |m| {
        m.write(DATA, &vector_data(1357)).unwrap();
    });
    vector_install(&mut trial, cpu, 4);
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
}

// spec: A64-OPT-10
#[test]
fn vector_mmx_projections_preserve_both_lanes_and_saturation() {
    for signed in [false, true] {
        for shift in [7, 8] {
            let image = Image::loop_body(|a, head, _| {
                a.movq(mm0, qword_ptr(esi)).unwrap();
                a.movq(mm1, mm0).unwrap();
                a.punpcklbw(mm0, mm7).unwrap();
                a.punpckhbw(mm1, mm7).unwrap();
                if signed {
                    a.psraw(mm0, shift).unwrap();
                    a.psraw(mm1, shift).unwrap();
                    a.packsswb(mm0, mm1).unwrap();
                } else {
                    a.psrlw(mm0, shift).unwrap();
                    a.psrlw(mm1, shift).unwrap();
                    a.packuswb(mm0, mm1).unwrap();
                }
                a.movq(qword_ptr(edi), mm0).unwrap();
                a.add(esi, 8).unwrap();
                a.add(edi, 8).unwrap();
                latch(a, head);
            });
            let mut cpu = initial(57);
            cpu.mmx[7] = 0x017f_80fe_ff42_01aa;
            let mut trial = Trial::new(
                &image,
                &cpu,
                format!("packed signed={signed} shift={shift}"),
                &[],
                |m| {
                    m.write(DATA, &vector_data(179)).unwrap();
                },
            );
            vector_install(&mut trial, cpu, 2);
            assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_unrolls_independent_packed_integer_iterations() {
    for xmm in [false, true] {
        let width = if xmm { 16 } else { 8 };
        let image = Image::loop_body(|a, head, _| {
            if xmm {
                a.movdqu(xmm0, xmmword_ptr(esi)).unwrap();
                a.paddusb(xmm0, xmm1).unwrap();
                a.movdqu(xmmword_ptr(edi), xmm0).unwrap();
            } else {
                a.movq(mm0, qword_ptr(esi)).unwrap();
                a.paddusb(mm0, mm1).unwrap();
                a.movq(qword_ptr(edi), mm0).unwrap();
            }
            a.add(esi, width).unwrap();
            a.add(edi, width).unwrap();
            latch(a, head);
        });
        let mut cpu = initial(49);
        cpu.xmm[1] = [122; 16];
        cpu.mmx[1] = 0x4161_8151_6171_8191;
        let data = vector_data(1239);
        let mut trial = Trial::new(&image, &cpu, format!("packed width {width}"), &[], |m| {
            m.write(DATA, &data).unwrap();
        });
        vector_install(&mut trial, cpu, 2);
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }
}

// spec: A64-OPT-10
#[test]
fn vector_spans_preserve_column_order_across_sign_latches() {
    for (columns, rotate) in [(2, false), (3, false), (4, false), (4, true)] {
        let image = Image::loop_body(|a, head, _| {
            for (n, mm) in [mm0, mm1, mm2, mm3].into_iter().take(columns).enumerate() {
                let src = (n + usize::from(rotate)) % columns;
                a.movq(mm, qword_ptr(esi + src * 8)).unwrap();
                a.por(mm, mm7).unwrap();
                a.movntq(qword_ptr(edi + n * 8), mm).unwrap();
            }
            a.add(esi, 8 * columns as i32).unwrap();
            a.add(edi, 8 * columns as i32).unwrap();
            a.sub(ecx, 8).unwrap();
            a.jns(head).unwrap();
        });
        let mut cpu = initial(8 * 70 - 1);
        cpu.mmx[7] = 0xff00_0000_ff00_0000;
        let data = vector_data(0x73a2);
        let mut trial = Trial::new(
            &image,
            &cpu,
            format!("qwords {columns} rotate={rotate}"),
            &[],
            |m| {
                m.write(DATA, &data).unwrap();
            },
        );
        vector_install(&mut trial, cpu, 2);
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert_ne!(trial.live.native.as_ref().unwrap().vector_regions(), 0);
    }
}

// spec: A64-OPT-8, A64-OPT-10, A64A-ROLE-3
#[test]
fn row_domain_guards_return_to_tier1_on_target_mismatch() {
    const SLOT: u32 = DATA + 0x8000;
    const PITCH: u32 = 64;
    let mut targets = [0; 2];
    let image = Image::assemble(
        |a, head, _| {
            a.call(dword_ptr(ebx)).unwrap();
            a.add(esi, PITCH as i32 - 64).unwrap();
            a.add(edi, PITCH as i32 - 64).unwrap();
            a.dec(edx).unwrap();
            a.jne(head).unwrap();
        },
        |a| {
            a.nop().unwrap();
            // The two targets have identical stream effects and different
            // architectural results, so a frozen slot is observable.
            for (i, target) in targets.iter_mut().enumerate() {
                *target = a.instructions().len();
                let mut inner = a.create_label();
                if i == 0 {
                    a.mov(ecx, 7).unwrap();
                    a.set_label(&mut inner).unwrap();
                    a.movq(mm0, qword_ptr(esi)).unwrap();
                    a.por(mm0, mm7).unwrap();
                    a.movntq(qword_ptr(edi), mm0).unwrap();
                    a.add(esi, 8).unwrap();
                    a.add(edi, 8).unwrap();
                    a.sub(ecx, 1).unwrap();
                    a.jns(inner).unwrap();
                } else {
                    let mut test = a.create_label();
                    a.mov(ecx, 8).unwrap();
                    a.test(ecx, ecx).unwrap();
                    a.jmp(test).unwrap();
                    a.set_label(&mut inner).unwrap();
                    a.movq(mm0, qword_ptr(esi)).unwrap();
                    a.por(mm0, mm6).unwrap();
                    a.movntq(qword_ptr(edi), mm0).unwrap();
                    a.add(esi, 8).unwrap();
                    a.add(edi, 8).unwrap();
                    a.dec(ecx).unwrap();
                    a.set_label(&mut test).unwrap();
                    a.jne(inner).unwrap();
                }
                a.ret().unwrap();
            }
        },
    );
    let locations = {
        let mut decoder = iced_x86::Decoder::with_ip(32, &image.code, u64::from(CODE), 0);
        decoder.iter().map(|inst| inst.ip32()).collect::<Vec<_>>()
    };
    let mut state = initial(0);
    state.eip = image.head;
    state.regs[2] = 200;
    state.regs[3] = SLOT;
    state.regs[7] = DATA + 0x4000;
    state.x87.regs[6] = adv_cpu_core::X87Register::from_parts(0x8f00_0000_8f00_0000, 0xffff);
    state.x87.regs[7] = adv_cpu_core::X87Register::from_parts(0xff00_0000_ff00_0000, 0xffff);
    state.refresh_mmx();
    let mut trial = Trial::new(
        &image,
        &state,
        "guarded row target",
        &[(DATA + 0x4000, HOST_PAGE)],
        |m| {
            m.map(DATA + 0x4000, HOST_PAGE, READ | WRITE).unwrap();
            m.map(SLOT, HOST_PAGE, READ | WRITE).unwrap();
            m.write(DATA, &vector_data(773)).unwrap();
            m.write(SLOT, &locations[targets[0]].to_le_bytes()).unwrap();
        },
    );
    trial.live.native.as_mut().unwrap().count_resident_entries = true;
    assert!(trial.try_install_at(state.clone()));
    for changed in [false, true] {
        if changed {
            for executor in [&mut trial.live, &mut trial.reference] {
                executor.state = state.clone();
                executor
                    .memory
                    .write(SLOT, &locations[targets[1]].to_le_bytes())
                    .unwrap();
            }
        }
        assert_eq!(trial.compare(40_000).0, RunOutcome::ReachedStop);
        let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
        assert!(counts[20 + usize::from(changed)] > 0, "{counts:?}");
    }
    let before = trial.live.native.as_ref().unwrap().span_counts(image.head);
    trial.live.native.as_mut().unwrap().wait_resident_builds();
    for executor in [&mut trial.live, &mut trial.reference] {
        executor.state = state.clone();
    }
    assert_eq!(trial.compare(40_000).0, RunOutcome::ReachedStop);
    let after = trial.live.native.as_ref().unwrap().span_counts(image.head);
    assert!(after[20] > before[20], "{before:?} -> {after:?}");
    assert_eq!(before[21], after[21]);
}

// spec: A64-OPT-8, A64-OPT-10
#[test]
fn row_domain_separates_pretest_and_latch_flags() {
    let image = Image::loop_body(|a, row, _| {
        let mut pixel = a.create_label();
        let mut test = a.create_label();
        a.mov(ecx, 8).unwrap();
        a.sub(ecx, 1).unwrap();
        a.jmp(test).unwrap();
        a.set_label(&mut pixel).unwrap();
        a.movq(mm0, qword_ptr(esi)).unwrap();
        a.por(mm0, mm7).unwrap();
        a.movntq(qword_ptr(edi), mm0).unwrap();
        a.sub(esi, 8).unwrap();
        a.sub(edi, 8).unwrap();
        a.sub(ecx, 1).unwrap();
        a.set_label(&mut test).unwrap();
        a.jns(pixel).unwrap();
        a.add(esi, 128).unwrap();
        a.add(edi, 128).unwrap();
        a.dec(edx).unwrap();
        a.jnz(row).unwrap();
    });
    let mut state = initial(0);
    state.eip = image.head;
    state.regs[2] = 58;
    state.regs[6] += 56;
    state.regs[7] += 56;
    state.mmx[7] = 0xff00_0000_ff00_0000;
    let mut trial = Trial::new(&image, &state, "shared sign branch", &[], |m| {
        m.write(DATA, &vector_data(773)).unwrap();
    });
    trial.live.native.as_mut().unwrap().count_resident_entries = true;
    assert!(trial.try_install_at(state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
    assert!(counts[20] > 0, "{counts:?}");
}

// spec: A64-OPT-8, A64-OPT-10
#[test]
fn row_domain_prices_the_main_strip_with_zero_or_short_tails() {
    const SOURCE: u32 = 0x2_0000;
    const DEST: u32 = 0x3_4000;
    const ROWS: u32 = 192;
    const WIDTH: u32 = 256;
    const SPACE: usize = 0x10000;

    let extra = [(DEST, SPACE)];
    for (aligned, tail) in [(false, 0), (false, 1), (true, 0)] {
        let bytes = if aligned { 16 } else { 8 };
        let image = Image::loop_body(|a, row, _| {
            let mut strip = a.create_label();
            let mut strip_test = a.create_label();
            let mut tail = a.create_label();
            let mut tail_test = a.create_label();
            a.mov(ecx, edx).unwrap();
            a.sub(ecx, bytes).unwrap();
            a.jmp(strip_test).unwrap();
            a.set_label(&mut strip).unwrap();
            if aligned {
                a.movaps(xmm0, xmmword_ptr(esi)).unwrap();
                a.orps(xmm0, xmm7).unwrap();
                a.movntps(xmmword_ptr(edi), xmm0).unwrap();
            } else {
                a.movq(mm0, qword_ptr(esi)).unwrap();
                a.por(mm0, mm7).unwrap();
                a.movntq(qword_ptr(edi), mm0).unwrap();
            }
            a.add(esi, bytes).unwrap();
            a.add(edi, bytes).unwrap();
            a.sub(ecx, bytes).unwrap();
            a.set_label(&mut strip_test).unwrap();
            a.jns(strip).unwrap();
            a.add(ecx, bytes).unwrap();
            a.jmp(tail_test).unwrap();
            a.set_label(&mut tail).unwrap();
            a.mov(al, byte_ptr(esi)).unwrap();
            a.mov(byte_ptr(edi), al).unwrap();
            a.inc(esi).unwrap();
            a.inc(edi).unwrap();
            a.dec(ecx).unwrap();
            a.set_label(&mut tail_test).unwrap();
            a.jne(tail).unwrap();
            if aligned {
                a.add(esi, eax).unwrap();
            }
            a.dec(ebx).unwrap();
            a.jne(row).unwrap();
        });
        let mut state = initial(0);
        state.eip = image.head;
        state.regs[2] = WIDTH + tail;
        state.regs[3] = ROWS;
        state.regs[6] = SOURCE;
        state.regs[7] = DEST;
        state.x87.regs[7] = adv_cpu_core::X87Register::from_parts(0xff00_0000_ff00_0000, 0xffff);
        state.refresh_mmx();
        let mut trial = Trial::new(
            &image,
            &state,
            format!("row tail {tail}, aligned {aligned}"),
            &extra,
            |m| {
                m.map(SOURCE, SPACE, READ | WRITE).unwrap();
                m.map(DEST, SPACE, READ | WRITE).unwrap();
                m.write(SOURCE, &vector_data(437)).unwrap();
            },
        );
        trial.live.native.as_mut().unwrap().count_resident_entries = true;
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(100_000).0, RunOutcome::ReachedStop);
        let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
        assert!(counts[20] > 0, "{counts:?}");
        if tail == 0 {
            for executor in [&mut trial.live, &mut trial.reference] {
                executor.state = state.clone();
                executor.state.regs[if aligned { 0 } else { 2 }] += 1;
            }
            if aligned {
                let mut run = trial.run_native(100_000).unwrap();
                let mut retired = u64::from(run.retired);
                if run.exit == Exit::Dispatch {
                    // The first row refusal publishes its retry policy at
                    // the owner boundary before replaying the scalar path.
                    run = trial.run_native(100_000 - retired).unwrap();
                    retired += u64::from(run.retired);
                }
                assert_eq!(run.exit, Exit::Event(crate::runtime::Event::Exception(13)));
                assert_eq!(
                    trial.reference.run(trial.stop, retired).unwrap(),
                    RunOutcome::Budget
                );
                trial.same_position_and_memory(retired, false);
            } else {
                assert_eq!(trial.compare(100_000).0, RunOutcome::ReachedStop);
            }
            let next = trial.live.native.as_ref().unwrap().span_counts(image.head);
            assert_eq!(next[20], counts[20]);
            assert!(next[22] > counts[22]);
        }
    }
}

// spec: A64-OPT-9, A64-OPT-10
#[test]
fn row_domain_clips_at_a_denied_page_in_both_directions() {
    const SOURCE: u32 = 0x2_0000;
    const DEST: u32 = DATA + HOST_PAGE as u32;
    const PITCH: i32 = 128;
    const ROWS: u32 = 160;
    for reverse in [false, true] {
        let image = Image::loop_body(|a, row, _| {
            let mut pixel = a.create_label();
            a.mov(ecx, 8).unwrap();
            a.set_label(&mut pixel).unwrap();
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.por(mm0, mm7).unwrap();
            a.movntq(qword_ptr(edi), mm0).unwrap();
            a.add(esi, 8).unwrap();
            a.add(edi, 8).unwrap();
            a.dec(ecx).unwrap();
            a.jne(pixel).unwrap();
            a.add(esi, if reverse { -PITCH - 64 } else { PITCH - 64 })
                .unwrap();
            a.add(edi, PITCH - 64).unwrap();
            a.dec(edx).unwrap();
            a.jne(row).unwrap();
        });
        let mut state = initial(0);
        state.eip = image.head;
        state.regs[2] = ROWS;
        state.regs[6] = if reverse {
            SOURCE + 0x8000 - 64
        } else {
            SOURCE
        };
        state.regs[7] = DEST;
        state.mmx[7] = 0xff00_0000_ff00_0000;
        let extra = [(DEST, 0x8000)];
        let mut trial = Trial::new(
            &image,
            &state,
            format!("clipped rows reverse={reverse}"),
            &extra,
            |m| {
                let denied = if reverse { SOURCE } else { SOURCE + 0x4000 };
                let ordinary = if reverse { SOURCE + 0x4000 } else { SOURCE };
                m.map(ordinary, HOST_PAGE, READ | WRITE).unwrap();
                m.map_shared_audio(denied, HOST_PAGE).unwrap();
                m.map(DEST, 0x8000, READ | WRITE).unwrap();
                m.write(ordinary, &vector_data(773)).unwrap();
            },
        );
        trial.live.native.as_mut().unwrap().count_resident_entries = true;
        assert!(trial.try_install_at(state));
        assert_eq!(trial.compare(20_000).0, RunOutcome::ReachedStop);
        let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
        assert!(counts[20] > 0, "{counts:?}");
    }
}

// spec: A64-OPT-8, A64-OPT-9
#[test]
fn failing_row_proof_is_withdrawn_with_diagnostics_off() {
    const SLOT: u32 = DATA + 0xc000;
    const SOURCE: u32 = DATA + 0x8000;
    let mut target = 0;
    let image = Image::assemble(
        |a, head, _| {
            a.call(dword_ptr(ebx)).unwrap();
            a.dec(edx).unwrap();
            a.jne(head).unwrap();
        },
        |a| {
            a.nop().unwrap();
            target = a.instructions().len();
            let mut inner = a.create_label();
            a.mov(ecx, 8).unwrap();
            a.set_label(&mut inner).unwrap();
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.por(mm0, mm7).unwrap();
            a.movntq(qword_ptr(edi), mm0).unwrap();
            a.add(esi, 8).unwrap();
            a.add(edi, 8).unwrap();
            a.dec(ecx).unwrap();
            a.jne(inner).unwrap();
            a.ret().unwrap();
        },
    );
    let locations = iced_x86::Decoder::with_ip(32, &image.code, u64::from(CODE), 0)
        .iter()
        .map(|inst| inst.ip32())
        .collect::<Vec<_>>();
    let mut state = initial(0);
    state.eip = image.head;
    state.regs[2] = 200;
    state.regs[3] = SLOT;
    state.regs[6] = SOURCE;
    state.regs[7] = DATA;
    let mut trial = Trial::new(&image, &state, "row backoff", &[], |m| {
        m.map(SLOT, HOST_PAGE, READ | WRITE).unwrap();
        m.write(SLOT, &locations[target].to_le_bytes()).unwrap();
        m.map_shared_audio(SOURCE, HOST_PAGE).unwrap();
    });
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
    for executor in [&mut trial.live, &mut trial.reference] {
        executor.state = state.clone();
    }
    assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
    assert!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .resident_arrivals(image.head)
            .is_none()
    );
}

// spec: A64-OPT-10
#[test]
fn vector_conditional_stores_match_every_ordered_arm_pair() {
    let image = |step: i32| {
        Image::loop_body(|a, head, _| {
            let mut done = a.create_label();
            let mut saturate = a.create_label();
            let mut copy = a.create_label();
            a.mov(ebp, dword_ptr(ebx)).unwrap();
            a.mov(eax, dword_ptr(esi + 4)).unwrap();
            a.or(eax, dword_ptr(esi)).unwrap();
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.test(eax, eax).unwrap();
            a.je(done).unwrap();
            a.cmp(eax, 0x00ff_ffff).unwrap();
            a.jbe(saturate).unwrap();
            a.cmp(eax, 0xff00_0000u32).unwrap();
            a.jae(copy).unwrap();
            a.movq(mm2, qword_ptr(edi)).unwrap();
            a.movq(mm3, mm2).unwrap();
            a.shr(eax, 24).unwrap();
            a.xor(eax, 255).unwrap();
            a.movd(mm1, eax).unwrap();
            a.pshufw(mm1, mm1, 0).unwrap();
            a.punpcklbw(mm2, mm7).unwrap();
            a.punpckhbw(mm3, mm7).unwrap();
            a.pmullw(mm2, mm1).unwrap();
            a.pmullw(mm3, mm1).unwrap();
            a.psrlw(mm2, 8).unwrap();
            a.psrlw(mm3, 8).unwrap();
            a.packuswb(mm2, mm3).unwrap();
            a.paddusb(mm0, mm2).unwrap();
            a.jmp(copy).unwrap();
            a.set_label(&mut saturate).unwrap();
            a.paddusb(mm0, qword_ptr(edi)).unwrap();
            a.set_label(&mut copy).unwrap();
            a.movq(qword_ptr(edi), mm0).unwrap();
            a.set_label(&mut done).unwrap();
            a.add(esi, step).unwrap();
            a.add(edi, step).unwrap();
            a.sub(ecx, 2).unwrap();
            a.jns(head).unwrap();
        })
    };
    let mut rng = Rng(1508);
    let mut data = Vec::new();
    for _ in 0..8 {
        for a in [0, 1, 112, 255] {
            for b in [0, 1, 112, 255] {
                for alpha in [a, a, b, b] {
                    let pixel = match alpha {
                        0 => 0,
                        1 => 1 | rng.next() as u32 & 0x00ff_ffff,
                        _ => (alpha << 24) | rng.next() as u32 & 0x00ff_ffff,
                    };
                    data.extend(pixel.to_le_bytes());
                }
            }
        }
    }
    // Store-free runs with a changed lane in the middle and a short tail.
    data.extend([0; 1000]);
    data[2491] = 97;
    for (in_place, step) in [(false, 8), (true, 8), (false, -8)] {
        let image = image(step);
        let mut cpu = initial((data.len() / 4 - 1) as u32);
        cpu.regs[3] = RESULTS;
        if in_place {
            cpu.regs[7] = DATA;
        }
        if step < 0 {
            let offset = data.len() as u32 - 8;
            cpu.regs[6] += offset;
            cpu.regs[7] += offset;
        }
        let mut trial = Trial::new(
            &image,
            &cpu,
            format!("conditional MMX, in place {in_place}, step {step}"),
            &[],
            |m| {
                m.write(DATA, &data).unwrap();
                m.write(OUTPUT, &vector_data(213)).unwrap();
                m.write(RESULTS, &97u32.to_le_bytes()).unwrap();
            },
        );
        trial.live.native.as_mut().unwrap().count_resident_entries = true;
        vector_install(&mut trial, cpu, 2);
        assert_eq!(trial.compare(30000).0, RunOutcome::ReachedStop);
        let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
        assert!(
            counts[4..20].iter().all(|&n| n > 0),
            "in place {in_place}: {counts:?}"
        );
    }
}

// spec: A64-OPT-10
#[test]
fn vector_dword_projections_keep_their_lanes_and_zero_extension() {
    let image = Image::loop_body(|a, head, _| {
        let mut change = a.create_label();
        let mut done = a.create_label();
        a.movq(mm0, qword_ptr(esi)).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(edx, dword_ptr(esi + 4)).unwrap();
        a.cmp(eax, edx).unwrap();
        a.jb(change).unwrap();
        a.jmp(done).unwrap();
        a.set_label(&mut change).unwrap();
        a.test(edx, 1).unwrap();
        a.je(done).unwrap();
        for reg in [eax, edx] {
            a.shr(reg, 5).unwrap();
            a.xor(reg, 0x1579).unwrap();
            a.add(reg, ebx).unwrap();
        }
        a.movd(mm1, eax).unwrap();
        a.movd(mm2, edx).unwrap();
        a.pshufw(mm1, mm1, 0x93).unwrap();
        a.pshufw(mm2, mm2, 0x4b).unwrap();
        a.paddw(mm0, mm1).unwrap();
        a.pxor(mm0, mm2).unwrap();
        a.movq(qword_ptr(edi), mm0).unwrap();
        a.set_label(&mut done).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let cpu = keyed_state(479);
    let mut trial = Trial::new(&image, &cpu, "projected dwords", &[], |m| {
        m.write(DATA, &vector_data(91)).unwrap();
    });
    trial.live.native.as_mut().unwrap().count_resident_entries = true;
    vector_install(&mut trial, cpu, 2);
    assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
    let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
    assert!(counts[4..13].iter().all(|&n| n > 0), "{counts:?}");
}

/// Loops whose first flags come from an operation that keeps some of the last
/// iteration's.
// spec: A64-FLAG-3, A64-OPT-6
#[test]
fn loops_that_start_with_a_shift_keep_exact_flags() {
    type Start = (&'static str, fn(&mut CodeAssembler));
    const STARTS: [Start; 9] = [
        ("shr 1", |a| a.shr(eax, 1).unwrap()),
        ("shr 24", |a| a.shr(eax, 24).unwrap()),
        ("shl 1", |a| a.shl(eax, 1).unwrap()),
        ("shl 31", |a| a.shl(eax, 31).unwrap()),
        ("sar 7", |a| a.sar(eax, 7).unwrap()),
        ("shr al, 8", |a| a.shr(al, 8).unwrap()),
        ("shl ax, 20", |a| a.shl(ax, 20).unwrap()),
        ("shr al, 9", |a| a.shr(al, 9).unwrap()),
        ("sahf", |a| a.sahf().unwrap()),
    ];
    let mut faults = 0;
    for (name, start) in STARTS {
        // The latch leaves OF and AF of the last `add`, or writes them.
        for writes in [false, true] {
            let image = Image::loop_body(|a, head, _| {
                let mut skip = a.create_label();
                a.mov(eax, dword_ptr(esi)).unwrap();
                start(a);
                a.jz(skip).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
                a.set_label(&mut skip).unwrap();
                if writes {
                    a.add(esi, 4).unwrap();
                    a.add(edi, 4).unwrap();
                    latch(a, head);
                } else {
                    a.lea(esi, dword_ptr(esi + 4)).unwrap();
                    a.lea(edi, dword_ptr(edi + 4)).unwrap();
                    a.add(ebx, dword_ptr(esi)).unwrap();
                    a.mov(eax, dword_ptr(esi)).unwrap();
                    a.and(ah, 0xbf).unwrap();
                    a.add(ebx, dword_ptr(esi)).unwrap();
                    a.sahf().unwrap();
                    a.jnz(head).unwrap();
                }
            });
            let cpu = initial(150);
            let context = format!("{name}, latch writes {writes}");
            let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                m.write(DATA, &vector_data(41)).unwrap();
            });
            assert!(trial.try_install_at(cpu.clone()), "{}", trial.context);
            for fuel in [37, 1, 2, 3, 5, 7, 11, 100, 401] {
                trial.compare(fuel);
                trial.same_state();
            }
            // A store that faults sees what the last iteration left.
            let boundary = SPECIAL + HOST_PAGE as u32;
            for stored in 1..12 {
                let mut cpu = cpu.clone();
                cpu.regs[7] = boundary - 4 * stored;
                let context = format!("{name}, latch writes {writes}, fault after {stored}");
                let extra = [(SPECIAL, HOST_PAGE)];
                let mut trial = Trial::new(&image, &cpu, context, &extra, |m| {
                    m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
                    m.protect(boundary, HOST_PAGE, READ).unwrap();
                    m.write(DATA, &vector_data(41)).unwrap();
                });
                assert!(trial.try_install_at(cpu), "{}", trial.context);
                let outcome = trial.live.run(trial.stop, 30_000).unwrap();
                assert_eq!(outcome, trial.reference.run(trial.stop, 30_000).unwrap());
                // Some of these never store, and a budget may end anywhere.
                if matches!(outcome, RunOutcome::WriteFault { .. }) {
                    faults += 1;
                    trial.same_state();
                }
            }
        }
    }
    assert!(faults > 100, "{faults}");
}

/// A pixel of so many bytes that a strip of so many lanes copies unless its
/// key test skips it.
type Keyed = (&'static str, u32, u8, fn(&mut CodeAssembler, CodeLabel));

const KEYED: [Keyed; 17] = [
    ("dword key", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, 0x00ff_00ff).unwrap();
        a.je(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("dword key in a register", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("zero dword", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.xor(eax, ebx).unwrap();
        a.test(eax, eax).unwrap();
        a.jz(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("stores the key only", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.jne(skip).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
    }),
    ("unsigned threshold", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, 0x0100_0000).unwrap();
        a.jb(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("half of both", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(edx, dword_ptr(edi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.and(eax, 0x00fe_fefe).unwrap();
        a.and(edx, 0x00fe_fefe).unwrap();
        a.add(eax, edx).unwrap();
        a.shr(eax, 1).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("a copy of every pixel as well", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi + 2048), eax).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("word key", 2, 8, |a, skip| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.cmp(ax, bx).unwrap();
        a.je(skip).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("byte key", 1, 16, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("zero byte", 1, 16, |a, skip| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.test(al, al).unwrap();
        a.jz(skip).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("half of a target read late", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(edx, dword_ptr(edi)).unwrap();
        a.and(eax, 0x00fe_fefe).unwrap();
        a.and(edx, 0x00fe_fefe).unwrap();
        a.add(eax, edx).unwrap();
        a.shr(eax, 1).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("two registers of the last stored pixel", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.jz(skip).unwrap();
        a.mov(edx, dword_ptr(edi)).unwrap();
        a.lea(ebp, dword_ptr(eax + edx)).unwrap();
        a.mov(dword_ptr(edi), ebp).unwrap();
    }),
    ("half of a 16-bit target", 2, 8, |a, skip| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.cmp(ax, bx).unwrap();
        a.je(skip).unwrap();
        a.movzx(edx, word_ptr(edi)).unwrap();
        a.and(eax, 0xf7de).unwrap();
        a.and(edx, 0xf7de).unwrap();
        a.shr(eax, 1).unwrap();
        a.shr(edx, 1).unwrap();
        a.add(eax, edx).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("low word of a register", 2, 8, |a, skip| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.cmp(ax, bx).unwrap();
        a.je(skip).unwrap();
        a.mov(dx, word_ptr(edi)).unwrap();
        a.xor(eax, edx).unwrap();
        a.and(eax, 0xffff).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("low byte of a register", 1, 16, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.mov(dl, byte_ptr(edi)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("a register wider than a pixel", 1, 8, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.mov(edx, eax).unwrap();
        a.shl(edx, 8).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("weighted bytes", 1, 8, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.movzx(edx, byte_ptr(edi)).unwrap();
        a.lea(edx, dword_ptr(edx + edx * 2)).unwrap();
        a.add(eax, edx).unwrap();
        a.shr(eax, 2).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
];

/// More than one test for each pixel.
const TESTED: [Keyed; 14] = [
    ("key, then alpha", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(edx, eax).unwrap();
        a.shr(edx, 24).unwrap();
        a.jz(skip).unwrap();
        a.mov(ebp, dword_ptr(edi)).unwrap();
        a.imul_2(ebp, edx).unwrap();
        a.add(eax, ebp).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("clear, opaque or blended", 4, 4, |a, skip| {
        let mut blend = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(edx, eax).unwrap();
        a.shr(edx, 24).unwrap();
        a.jz(skip).unwrap();
        a.cmp(edx, 255).unwrap();
        a.jne(blend).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.jmp(skip).unwrap();
        a.set_label(&mut blend).unwrap();
        a.mov(ebp, dword_ptr(edi)).unwrap();
        a.and(ebp, 0x00fe_fefe).unwrap();
        a.shr(ebp, 1).unwrap();
        a.add(eax, ebp).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("two ways to one store", 4, 4, |a, skip| {
        let mut copy = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, 0x0100_0000).unwrap();
        a.jb(skip).unwrap();
        a.cmp(eax, 0xff00_0000u32).unwrap();
        a.jae(copy).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(edx, dword_ptr(edi)).unwrap();
        a.xor(eax, edx).unwrap();
        a.set_label(&mut copy).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("either of two keys", 4, 4, |a, skip| {
        let mut store = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.jne(store).unwrap();
        a.cmp(dword_ptr(edi), 0).unwrap();
        a.jne(skip).unwrap();
        a.set_label(&mut store).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("negative", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.test(eax, eax).unwrap();
        a.js(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("not negative", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, 0).unwrap();
        a.jns(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("negative difference", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, 0x0080_0000).unwrap();
        a.js(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("signed after a zero test", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.test(eax, eax).unwrap();
        a.jle(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("a clamp after the key", 1, 8, |a, skip| {
        let mut fits = a.create_label();
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.movzx(edx, byte_ptr(edi)).unwrap();
        a.add(eax, edx).unwrap();
        a.cmp(eax, 255).unwrap();
        a.jbe(fits).unwrap();
        a.mov(eax, 255).unwrap();
        a.set_label(&mut fits).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("a clamp before the key", 1, 16, |a, skip| {
        let mut fits = a.create_label();
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(eax, 0x30).unwrap();
        a.jae(fits).unwrap();
        a.mov(eax, 0x30).unwrap();
        a.nop().unwrap();
        a.nop().unwrap();
        a.set_label(&mut fits).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("two word tests", 2, 8, |a, skip| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.cmp(ax, bx).unwrap();
        a.je(skip).unwrap();
        a.movzx(edx, word_ptr(edi)).unwrap();
        a.cmp(edx, 0x400).unwrap();
        a.jb(skip).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("two byte tests", 1, 16, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.mov(dl, byte_ptr(edi)).unwrap();
        a.cmp(dl, 2).unwrap();
        a.jb(skip).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("a register set without a store", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.lea(edx, dword_ptr(eax + 7)).unwrap();
    }),
    ("a byte register set without a store", 1, 16, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.cmp(al, bl).unwrap();
        a.jne(skip).unwrap();
        a.mov(dl, al).unwrap();
        a.nop().unwrap();
    }),
];

fn keyed_image((_, width, _, pixel): Keyed, down: bool) -> Image {
    Image::loop_body(|a, head, _| {
        let mut skip = a.create_label();
        pixel(a, skip);
        a.set_label(&mut skip).unwrap();
        let step = if down { -(width as i32) } else { width as i32 };
        a.add(esi, step).unwrap();
        a.add(edi, step).unwrap();
        latch(a, head);
    })
}

/// Pixels in runs that skip, runs that store, and strips that mix both.
fn keyed_data((name, width, ..): Keyed) -> Vec<u8> {
    let mut rng = Rng(0xc010);
    let key = if name.starts_with("zero byte") {
        0
    } else {
        0x00ff_00ffu32
    };
    (0..4096 / width)
        .flat_map(|n| {
            let skips = match n / 64 % 4 {
                0 => true,
                1 => false,
                2 => rng.next().is_multiple_of(2),
                _ => rng.next().is_multiple_of(9),
            };
            let alpha = match n / 16 % 4 {
                0 => 1,
                1 => 255,
                2 => 0,
                _ => rng.next() as u32 % 256,
            };
            let pixel = if skips {
                key
            } else {
                rng.next() as u32 & 0x00ff_ffff | (alpha << 24)
            };
            pixel.to_le_bytes().into_iter().take(width as usize)
        })
        .collect()
}

fn keyed_state(count: u32) -> CpuState {
    let mut cpu = initial(count);
    cpu.regs[2] = 0x1234_5678;
    cpu.regs[3] = 0x00ff_00ff;
    cpu
}

// spec: A64-OPT-10
#[test]
fn vector_keyed_copies_store_only_the_lanes_that_store() {
    for keyed in KEYED.into_iter().chain(TESTED) {
        let (name, width, lanes, _) = keyed;
        let mut data = keyed_data(keyed);
        // The scalar tail skips its pixels, so it sets no register anew.
        let key = data[..32].to_vec();
        data[968..1000].copy_from_slice(&key);
        for down in [false, true] {
            let image = keyed_image(keyed, down);
            for (count, in_place, fuel) in [
                (1000 / width, false, None),
                (1000 / width + 3, false, Some(700)),
                (1000 / width, true, None),
            ] {
                let mut cpu = keyed_state(count);
                if in_place {
                    cpu.regs[7] = DATA;
                }
                if down {
                    cpu.regs[6] += (count - 1) * width;
                    cpu.regs[7] += (count - 1) * width;
                }
                let context = format!("{name}, down {down} in place {in_place} fuel {fuel:?}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(OUTPUT, &vector_data(77)).unwrap();
                    m.write(DATA, &data).unwrap();
                });
                trial.live.native.as_mut().unwrap().count_resident_entries = true;
                vector_install(&mut trial, cpu, lanes);
                if let Some(fuel) = fuel {
                    trial.compare(fuel);
                }
                assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
                trial.same_state();
                let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
                let cases = if name.ends_with("without a store") {
                    &counts[..0]
                } else {
                    &counts[4..7]
                };
                assert!(
                    counts[3] > 0 && cases.iter().all(|&n| n > 0),
                    "{}: {counts:?}",
                    trial.context
                );
            }
        }
    }
}

/// Registers that add up something of each pixel.
const SUMS: [Keyed; 43] = [
    ("sum of bytes", 1, 16, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
    }),
    ("sum of words", 2, 8, |a, _| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
    }),
    ("sum of dwords", 4, 4, |a, _| {
        a.add(edx, dword_ptr(esi)).unwrap();
    }),
    ("byte checksum", 1, 16, |a, _| {
        a.add(dl, byte_ptr(esi)).unwrap();
    }),
    ("word checksum", 2, 8, |a, _| {
        a.add(dx, word_ptr(esi)).unwrap();
    }),
    ("difference of dwords", 4, 4, |a, _| {
        a.sub(edx, dword_ptr(esi)).unwrap();
    }),
    ("difference of bytes", 1, 16, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.sub(edx, eax).unwrap();
    }),
    ("exclusive or of dwords", 4, 4, |a, _| {
        a.xor(edx, dword_ptr(esi)).unwrap();
    }),
    ("exclusive or of words", 2, 8, |a, _| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.xor(edx, eax).unwrap();
    }),
    ("exclusive or of byte registers", 1, 16, |a, _| {
        a.xor(dl, byte_ptr(esi)).unwrap();
    }),
    ("sum past a byte", 1, 16, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.lea(edx, dword_ptr(edx + eax * 2 + 1)).unwrap();
    }),
    ("sum and difference", 1, 4, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
        a.sub(edx, ebx).unwrap();
    }),
    ("count of keys", 1, 16, |a, skip| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.jne(skip).unwrap();
        a.inc(edx).unwrap();
    }),
    ("count down of others", 2, 8, |a, skip| {
        a.mov(ax, word_ptr(esi)).unwrap();
        a.cmp(ax, bx).unwrap();
        a.je(skip).unwrap();
        a.dec(edx).unwrap();
    }),
    ("three less for each key", 1, 16, |a, skip| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.jne(skip).unwrap();
        a.add(edx, -3).unwrap();
    }),
    ("count of stored pixels", 4, 4, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.inc(edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("two sums of a choice", 4, 4, |a, skip| {
        let mut other = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(other).unwrap();
        a.add(edx, eax).unwrap();
        a.add(ebp, 3).unwrap();
        a.jmp(skip).unwrap();
        a.set_label(&mut other).unwrap();
        a.sub(edx, 5).unwrap();
    }),
    ("stored byte totals", 1, 16, |a, _| {
        a.add(dl, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), dl).unwrap();
    }),
    ("stored word totals", 2, 8, |a, _| {
        a.add(dx, word_ptr(esi)).unwrap();
        a.mov(word_ptr(edi), dx).unwrap();
    }),
    ("stored dword totals", 4, 4, |a, _| {
        a.add(edx, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
    }),
    ("stored byte differences", 1, 16, |a, _| {
        a.sub(dl, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), dl).unwrap();
    }),
    ("stored chain of exclusive or", 1, 16, |a, _| {
        a.xor(dl, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), dl).unwrap();
    }),
    ("total stored before the addition", 4, 4, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
        a.add(edx, eax).unwrap();
    }),
    ("stored counter", 4, 4, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.xor(eax, edx).unwrap();
        a.add(edx, 7).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("sum of sums", 4, 4, |a, _| {
        a.add(edx, dword_ptr(esi)).unwrap();
        a.add(ebp, edx).unwrap();
    }),
    ("hash of bytes", 1, 16, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.imul_3(edx, edx, 31).unwrap();
        a.add(edx, eax).unwrap();
    }),
    ("hash with a shift", 1, 16, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.mov(ebx, edx).unwrap();
        a.shl(ebx, 5).unwrap();
        a.add(edx, ebx).unwrap();
        a.add(edx, eax).unwrap();
    }),
    ("hash that adds first", 4, 4, |a, _| {
        a.add(edx, dword_ptr(esi)).unwrap();
        a.add(edx, 77).unwrap();
        a.imul_3(edx, edx, 0x0101_0193).unwrap();
        a.sub(edx, 5).unwrap();
    }),
    ("hash of words in a word", 2, 8, |a, _| {
        a.mov(ax, dx).unwrap();
        a.shl(ax, 4).unwrap();
        a.sub(ax, dx).unwrap();
        a.add(ax, word_ptr(esi)).unwrap();
        a.mov(dx, ax).unwrap();
    }),
    ("rotating checksum", 1, 4, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.rol(edx, 5).unwrap();
        a.xor(edx, eax).unwrap();
    }),
    ("checksum that rotates last", 4, 4, |a, _| {
        a.xor(edx, dword_ptr(esi)).unwrap();
        a.xor(edx, 0x1234_5678).unwrap();
        a.ror(edx, 7).unwrap();
    }),
    ("congruential key", 1, 4, |a, _| {
        a.imul_3(edx, edx, 0x343fd).unwrap();
        a.add(edx, 0x0026_9ec3).unwrap();
        a.mov(eax, edx).unwrap();
        a.shr(eax, 16).unwrap();
        a.xor(al, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("congruential key used first", 4, 4, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.xor(eax, edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.imul_3(edx, edx, 0x0019_660d).unwrap();
        a.add(edx, 0x3c6e_f35f).unwrap();
    }),
    ("key that only multiplies", 4, 4, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(eax, edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.imul_3(edx, edx, 0x0001_0dcd).unwrap();
    }),
    ("rotating key", 4, 4, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.xor(eax, edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.rol(edx, 3).unwrap();
    }),
    ("rotating key with a constant", 4, 4, |a, _| {
        a.ror(edx, 11).unwrap();
        a.xor(edx, 0x5bd1_e995).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.xor(eax, edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("key that takes in the text", 4, 4, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.imul_3(edx, edx, 0x0101_0193).unwrap();
        a.add(edx, eax).unwrap();
        a.xor(eax, edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("byte key", 1, 16, |a, _| {
        a.mov(al, dl).unwrap();
        a.shl(al, 2).unwrap();
        a.add(dl, al).unwrap();
        a.add(dl, 0x35).unwrap();
        a.mov(al, byte_ptr(esi)).unwrap();
        a.xor(al, dl).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("two sums over each other", 1, 16, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
        a.add(ebp, edx).unwrap();
    }),
    ("wide sum of dwords", 4, 4, |a, _| {
        a.add(edx, dword_ptr(esi)).unwrap();
        a.adc(ebp, 0).unwrap();
    }),
    ("wide sum of bytes", 1, 4, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
        a.adc(ebp, 7).unwrap();
    }),
    ("wide difference of dwords", 4, 4, |a, _| {
        a.sub(edx, dword_ptr(esi)).unwrap();
        a.sbb(ebp, 0).unwrap();
    }),
    ("sum and last of the stored pixels", 1, 16, |a, skip| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.je(skip).unwrap();
        a.add(dl, al).unwrap();
        a.mov(ebp, eax).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
];

// spec: A64-OPT-10
#[test]
fn vector_sums_leave_every_bit_exact() {
    for keyed in SUMS {
        let (name, width, lanes, _) = keyed;
        let data = vector_data(0x5d).into_iter().zip(keyed_data(keyed));
        // Runs of keys between bytes that reach every bit.
        let data = data
            .enumerate()
            .map(|(n, (any, pixel))| if n / 48 % 3 == 0 { pixel } else { any })
            .collect::<Vec<_>>();
        for down in [false, true] {
            let image = keyed_image(keyed, down);
            for (count, fuel) in [(1000 / width, 0), (1000 / width + 1, 333), (3, 0)] {
                let mut cpu = keyed_state(count);
                cpu.regs[2] = 0xffff_fff0;
                if down {
                    cpu.regs[6] += (count - 1) * width;
                    cpu.regs[7] += (count - 1) * width;
                }
                let context = format!("{name}, down {down} count {count}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(DATA, &data).unwrap();
                });
                trial.live.native.as_mut().unwrap().count_resident_entries = true;
                vector_install(&mut trial, cpu, lanes);
                trial.compare(fuel);
                assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
                trial.same_state();
                let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
                assert!(count == 3 || counts[3] > 0, "{}: {counts:?}", trial.context);
            }
        }
    }
}

/// Pixels that add to one stored earlier: the bytes from one iteration to the
/// next, and an iteration that moves up or down.
type Echoed = (&'static str, u32, fn(&mut CodeAssembler, i32));
const ECHOES: [Echoed; 15] = [
    ("bytes one apart", 1, |a, sign| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("bytes two apart", 1, |a, sign| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - 2 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("bytes three apart", 1, |a, sign| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - 3 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("bytes four apart", 1, |a, sign| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - 4 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("bytes eight apart", 1, |a, sign| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - 8 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("exclusive or of bytes", 1, |a, sign| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.xor(al, byte_ptr(edi - sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("words", 2, |a, sign| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.movzx(edx, word_ptr(edi - 2 * sign)).unwrap();
        a.add(eax, edx).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("words three apart", 2, |a, sign| {
        a.mov(ax, word_ptr(esi)).unwrap();
        a.add(ax, word_ptr(edi - 6 * sign)).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("dwords", 4, |a, sign| {
        a.mov(eax, dword_ptr(edi - 4 * sign)).unwrap();
        a.sub(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("dwords two apart", 4, |a, sign| {
        a.mov(eax, dword_ptr(edi - 8 * sign)).unwrap();
        a.add(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("a counter in memory", 4, |a, sign| {
        a.mov(eax, dword_ptr(edi - 4 * sign)).unwrap();
        a.add(eax, 5).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("two counters in memory", 4, |a, sign| {
        a.mov(eax, dword_ptr(edi - 8 * sign)).unwrap();
        a.add(eax, 5).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("in place", 1, |a, sign| {
        a.mov(al, byte_ptr(edi - sign)).unwrap();
        a.add(byte_ptr(edi), al).unwrap();
    }),
    ("three columns", 3, |a, sign| {
        for at in 0..3 {
            a.mov(al, byte_ptr(esi + at)).unwrap();
            a.add(al, byte_ptr(edi + at - 3 * sign)).unwrap();
            a.mov(byte_ptr(edi + at), al).unwrap();
        }
    }),
    ("four columns", 4, |a, sign| {
        for at in 0..4 {
            a.mov(al, byte_ptr(esi + at)).unwrap();
            a.add(al, byte_ptr(edi + at - 4 * sign)).unwrap();
            a.mov(byte_ptr(edi + at), al).unwrap();
        }
    }),
];

/// The same with what a strip cannot add up. These stay exact in any form.
const NOT_SUMS: [Echoed; 5] = [
    ("average", 1, |a, sign| {
        a.movzx(eax, byte_ptr(edi - sign)).unwrap();
        a.shr(eax, 1).unwrap();
        a.add(al, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("sum of the last two", 1, |a, sign| {
        a.mov(al, byte_ptr(edi - sign)).unwrap();
        a.add(al, byte_ptr(edi - 2 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("two columns of two pixels", 2, |a, sign| {
        for at in 0..2 {
            a.mov(al, byte_ptr(esi + at)).unwrap();
            a.add(al, byte_ptr(edi + at - 4 * sign)).unwrap();
            a.mov(byte_ptr(edi + at), al).unwrap();
        }
    }),
    ("only some stores", 1, |a, sign| {
        let mut skip = a.create_label();
        a.mov(al, byte_ptr(esi)).unwrap();
        a.test(al, 1).unwrap();
        a.jz(skip).unwrap();
        a.add(al, byte_ptr(edi - sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.set_label(&mut skip).unwrap();
        a.nop().unwrap();
    }),
    ("bytes of a dword", 4, |a, sign| {
        a.mov(eax, dword_ptr(edi - 4 * sign)).unwrap();
        a.add(al, byte_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
];

// spec: A64-OPT-10
#[test]
fn vector_sums_through_memory_match_the_interpreter() {
    let data = vector_data(0x77);
    for (at, (name, step, body)) in ECHOES.into_iter().chain(NOT_SUMS).enumerate() {
        let sums = at < ECHOES.len();
        for sign in [1, -1] {
            let image = Image::loop_body(|a, head, _| {
                body(a, sign);
                a.add(esi, sign * step as i32).unwrap();
                a.add(edi, sign * step as i32).unwrap();
                latch(a, head);
            });
            let whole = 960 / step;
            for (count, fuel) in [(whole, 0), (whole + 1, 333), (whole - 5, 77), (3, 0)] {
                let mut cpu = keyed_state(count);
                cpu.regs[7] += 64;
                if sign < 0 {
                    cpu.regs[6] += (count - 1) * step;
                    cpu.regs[7] += (count - 1) * step;
                }
                let context = format!("{name}, sign {sign} count {count}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(DATA, &data).unwrap();
                });
                trial.live.native.as_mut().unwrap().count_resident_entries = true;
                let compiled =
                    crate::jit_map::collect_vectorized(|| assert!(trial.try_install_at(cpu)));
                assert!(!sums || !compiled.is_empty(), "{}", trial.context);
                trial.compare(fuel);
                assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
                trial.same_state();
                let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
                assert!(
                    !sums || count == 3 || counts[3] > 0,
                    "{}: {counts:?}",
                    trial.context
                );
            }
        }
    }
}

/// The same with a source of wider elements, whose size comes first.
const NARROWED: [Echoed; 3] = [
    ("bytes of words two apart", 2, |a, sign| {
        a.mov(ax, word_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - 2 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("bytes of dwords six apart", 4, |a, sign| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi - 6 * sign)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("a second store in between", 4, |a, sign| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(al, byte_ptr(edi)).unwrap();
        a.mov(byte_ptr(edi + 8 * sign), al).unwrap();
        a.mov(byte_ptr(edi + sign), 1).unwrap();
    }),
];

// spec: A64-OPT-10
#[test]
fn vector_sums_through_narrower_memory_match_the_interpreter() {
    let data = vector_data(0x77);
    for (name, step, body) in NARROWED {
        for sign in [1, -1] {
            let image = Image::loop_body(|a, head, _| {
                body(a, sign);
                a.add(esi, sign * step as i32).unwrap();
                a.add(edi, sign).unwrap();
                latch(a, head);
            });
            let count = 200;
            let mut cpu = keyed_state(count);
            cpu.regs[7] += 64;
            if sign < 0 {
                cpu.regs[6] += (count - 1) * step;
                cpu.regs[7] += count - 1;
            }
            let context = format!("{name}, sign {sign}");
            let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                m.write(DATA, &data).unwrap();
            });
            assert!(trial.try_install_at(cpu), "{}", trial.context);
            assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
            trial.same_state();
        }
    }
}

/// Registers that add multiples of each other and of what a loop only reads.
const DOTS: [Echoed; 14] = [
    ("two sums of a byte", 1, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
        a.add(ebp, edx).unwrap();
    }),
    ("two sums of sixteen bytes", 16, |a, _| {
        for at in 0..16 {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.add(edx, eax).unwrap();
            a.add(ebp, edx).unwrap();
        }
    }),
    ("two sums of four bytes", 4, |a, _| {
        for at in 0..4 {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.add(edx, eax).unwrap();
            a.add(ebp, edx).unwrap();
        }
    }),
    ("two sums of words", 2, |a, _| {
        a.movzx(eax, word_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
        a.add(ebp, edx).unwrap();
    }),
    ("two sums of dwords", 4, |a, _| {
        a.add(edx, dword_ptr(esi)).unwrap();
        a.add(ebp, edx).unwrap();
        a.add(ebp, 9).unwrap();
    }),
    ("sum of eight bytes", 8, |a, _| {
        for at in 0..8 {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.add(edx, eax).unwrap();
        }
    }),
    ("difference of eight bytes", 8, |a, _| {
        for at in 0..8 {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.sub(edx, eax).unwrap();
        }
    }),
    ("hash of a byte", 1, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.imul_3(edx, edx, 31).unwrap();
        a.lea(edx, dword_ptr(edx + eax + 3)).unwrap();
    }),
    ("hash of two words", 4, |a, _| {
        for at in [0, 2] {
            a.movzx(eax, word_ptr(esi + at)).unwrap();
            a.imul_3(edx, edx, 0x0101_0193).unwrap();
            a.sub(edx, eax).unwrap();
        }
    }),
    ("hash of dwords", 4, |a, _| {
        a.imul_3(edx, edx, 0x0101_0193).unwrap();
        a.add(edx, dword_ptr(esi)).unwrap();
    }),
    ("large weights", 4, |a, _| {
        for (at, times) in [(0, 0x80), (1, 0x7f), (2, 0), (3, 1)] {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.imul_3(eax, eax, times).unwrap();
            a.add(edx, eax).unwrap();
        }
    }),
    ("weights too large for a pair", 4, |a, _| {
        for (at, times) in [(0, 0xff), (1, 0x81), (2, 0xf0), (3, 3)] {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.imul_3(eax, eax, times).unwrap();
            a.add(edx, eax).unwrap();
        }
    }),
    ("weights past a byte", 4, |a, _| {
        for (at, times) in [(0, 0x81), (1, 0xff), (2, 0x100), (3, 3)] {
            a.movzx(eax, byte_ptr(esi + at)).unwrap();
            a.imul_3(eax, eax, times).unwrap();
            a.add(edx, eax).unwrap();
        }
    }),
    ("three sums", 1, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(edx, eax).unwrap();
        a.lea(ebp, dword_ptr(ebp + edx * 2)).unwrap();
        a.sub(ebx, ebp).unwrap();
    }),
];

// spec: A64-OPT-10
#[test]
fn vector_sums_of_products_leave_every_bit_exact() {
    let mut data = vector_data(0x99);
    data[64..160].fill(0xff);
    for (name, step, body) in DOTS {
        for sign in [1, -1] {
            let image = Image::loop_body(|a, head, _| {
                body(a, sign);
                a.add(esi, sign * step as i32).unwrap();
                latch(a, head);
            });
            let whole = 960 / step;
            for (count, fuel) in [(whole, 0), (whole + 1, 333), (whole - 5, 77), (3, 0)] {
                let mut cpu = keyed_state(count);
                if sign < 0 {
                    cpu.regs[6] += (count - 1) * step;
                }
                let context = format!("{name}, sign {sign} count {count}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(DATA, &data).unwrap();
                });
                trial.live.native.as_mut().unwrap().count_resident_entries = true;
                vector_install(&mut trial, cpu, 16 / step as u8);
                trial.compare(fuel);
                assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
                trial.same_state();
                let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
                assert!(count == 3 || counts[3] > 0, "{}: {counts:?}", trial.context);
            }
        }
    }
}

/// Sums whose parts do not simply add up. These stay exact in any form.
const INEXACT: [Keyed; 7] = [
    ("scaled between rotations", 4, 0, |a, _| {
        a.rol(edx, 1).unwrap();
        a.shl(edx, 1).unwrap();
        a.ror(edx, 1).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
        a.add(edx, 0x4000_0001).unwrap();
    }),
    ("only scaled between rotations", 4, 0, |a, _| {
        a.rol(edx, 1).unwrap();
        a.imul_3(edx, edx, 3).unwrap();
        a.ror(edx, 1).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
    }),
    ("a bit set between rotations", 1, 0, |a, skip| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.cmp(al, bl).unwrap();
        a.jne(skip).unwrap();
        a.ror(edx, 8).unwrap();
        a.xor(edx, 1).unwrap();
        a.rol(edx, 8).unwrap();
    }),
    ("an addition between rotations", 4, 0, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.jne(skip).unwrap();
        a.ror(edx, 16).unwrap();
        a.add(edx, eax).unwrap();
        a.rol(edx, 16).unwrap();
    }),
    ("both of two byte totals", 4, 0, |a, _| {
        a.add(dl, 0x71).unwrap();
        a.add(bl, 0x92).unwrap();
        a.movzx(eax, dl).unwrap();
        a.movzx(ebp, bl).unwrap();
        a.and(eax, ebp).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("both of two narrow sums", 4, 0, |a, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.lea(ebp, dword_ptr(eax + 0x71)).unwrap();
        a.add(eax, 0x92).unwrap();
        a.and(eax, 0xff).unwrap();
        a.and(ebp, 0x7f).unwrap();
        a.and(eax, ebp).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("both of a byte and a narrow total", 4, 0, |a, _| {
        a.add(dl, 0x71).unwrap();
        a.add(bl, 0x92).unwrap();
        a.movzx(eax, dl).unwrap();
        a.movzx(ebp, bl).unwrap();
        a.and(ebp, 0x7f).unwrap();
        a.and(eax, ebp).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
];

// spec: A64-OPT-10
#[test]
fn vector_sums_of_mixed_steps_match_the_interpreter() {
    for keyed in INEXACT {
        let data = keyed_data(keyed);
        for down in [false, true] {
            let image = keyed_image(keyed, down);
            for seed in [0x4000_0000, 0xffff_fff0, 0x1234_56ff] {
                let count = 1000 / keyed.1;
                let mut cpu = keyed_state(count);
                cpu.regs[2] = seed;
                if down {
                    cpu.regs[6] += (count - 1) * keyed.1;
                    cpu.regs[7] += (count - 1) * keyed.1;
                }
                let context = format!("{}, down {down} seed {seed:x}", keyed.0);
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(DATA, &data).unwrap();
                });
                assert!(trial.try_install_at(cpu), "{}", trial.context);
                assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
                trial.same_state();
            }
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_plans_stay_small_for_shared_operands() {
    // Each step asks for its operand under two masks.
    let image = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        for bit in 0..26 {
            a.mov(ebx, eax).unwrap();
            a.and(ebx, !(1 << bit)).unwrap();
            a.xor(eax, ebx).unwrap();
        }
        a.add(edx, eax).unwrap();
        a.add(esi, 4).unwrap();
        latch(a, head);
    });
    let cpu = keyed_state(200);
    let mut trial = Trial::new(&image, &cpu, "shared operands", &[], |m| {
        m.write(DATA, &vector_data(0x31)).unwrap();
    });
    assert!(trial.try_install_at(cpu));
    assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
}

/// Loops that may stay scalar, but must not batch into something else.
const HAZARDS: [Keyed; 8] = [
    ("a read between stores of every pixel", 4, 0, |a, skip| {
        a.mov(dword_ptr(edi), ebx).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.jne(skip).unwrap();
        a.mov(dword_ptr(edi + 2048), eax).unwrap();
    }),
    ("a target read before its store", 4, 0, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(ebp, dword_ptr(edi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(dword_ptr(edi + 2048), ebp).unwrap();
    }),
    ("a register exchanged many times", 1, 0, |a, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.mov(ebp, eax).unwrap();
        a.mov(ebx, eax).unwrap();
        for bit in 0..10 {
            let mut next = a.create_label();
            a.cmp(eax, bit * 25 + 3).unwrap();
            a.jb(next).unwrap();
            a.mov(ebx, ebp).unwrap();
            a.mov(ebp, edx).unwrap();
            a.mov(edx, ebx).unwrap();
            a.set_label(&mut next).unwrap();
        }
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("a wide register that only a store sets", 4, 0, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.movd(xmm0, dword_ptr(edi)).unwrap();
        a.pcmpeqb(xmm0, xmm0).unwrap();
        a.movd(dword_ptr(edi), xmm0).unwrap();
    }),
    ("negative word", 2, 0, |a, skip| {
        a.mov(ax, word_ptr(esi)).unwrap();
        a.cmp(ax, 0x7123).unwrap();
        a.js(skip).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
    }),
    ("not negative byte", 1, 0, |a, skip| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.sub(al, 0x71).unwrap();
        a.jns(skip).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
    }),
    ("a high byte", 4, 0, |a, skip| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.mov(dh, al).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
    }),
    ("a byte or the whole register", 4, 0, |a, skip| {
        let mut whole = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.cmp(eax, ebx).unwrap();
        a.je(skip).unwrap();
        a.cmp(eax, 0x8000_0000u32).unwrap();
        a.jb(whole).unwrap();
        a.mov(dl, al).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.jmp(skip).unwrap();
        a.set_label(&mut whole).unwrap();
        a.lea(edx, dword_ptr(eax + 9)).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
    }),
];

// spec: A64-OPT-10
#[test]
fn vector_keyed_hazards_match_the_interpreter() {
    for keyed in HAZARDS {
        let (name, width, ..) = keyed;
        let mut data = keyed_data(keyed);
        let key = data[..32].to_vec();
        data[968..1000].copy_from_slice(&key);
        for (down, shift) in [(false, 0), (true, 0), (false, 1), (true, 1), (false, -1)] {
            for apart in [true, false] {
                let image = keyed_image(keyed, down);
                let count = 1000 / width;
                let mut cpu = keyed_state(count);
                if !apart {
                    cpu.regs[7] = (DATA + 64).wrapping_add_signed(shift * width as i32);
                    cpu.regs[6] = DATA + 64;
                }
                if down {
                    cpu.regs[6] += (count - 1) * width;
                    cpu.regs[7] += (count - 1) * width;
                }
                let context = format!("{name}, down {down} apart {apart} shift {shift}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(OUTPUT, &vector_data(77)).unwrap();
                    m.write(DATA, &data).unwrap();
                });
                assert!(trial.try_install_at(cpu), "{}", trial.context);
                assert_eq!(trial.compare(100_000).0, RunOutcome::ReachedStop);
                trial.same_state();
            }
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_conditional_arms_compare_their_own_values() {
    let image = Image::loop_body(|a, head, _| {
        let mut joined = a.create_label();
        a.movq(mm0, qword_ptr(esi)).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.test(eax, eax).unwrap();
        a.jz(joined).unwrap();
        a.mov(eax, 7).unwrap();
        a.set_label(&mut joined).unwrap();
        a.mov(edx, 0).unwrap();
        a.cmp(eax, 7).unwrap();
        a.cmove(edx, ebx).unwrap();
        a.movd(mm1, edx).unwrap();
        a.movq(qword_ptr(edi), mm1).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let mut rng = Rng(5);
    let data = (0..200)
        .flat_map(|_| [rng.next() as u32 & 1, rng.next() as u32])
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    let cpu = keyed_state(190);
    let mut trial = Trial::new(&image, &cpu, "joined arms", &[], |m| {
        m.write(DATA, &data).unwrap();
    });
    vector_install(&mut trial, cpu, 2);
    assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
    trial.same_state();
}

/// The one lane that sets a register, at each place of two strips.
// spec: A64-OPT-10
#[test]
fn vector_keyed_registers_come_from_the_last_lane_that_sets_them() {
    const SETS: [Keyed; 6] = [
        ("dword", 4, 4, |a, skip| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.je(skip).unwrap();
            a.lea(edx, dword_ptr(eax + 7)).unwrap();
        }),
        ("dword of ones", 4, 4, |a, skip| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.cmp(eax, 0x0100_0000).unwrap();
            a.jb(skip).unwrap();
            a.lea(edx, dword_ptr(eax + 7)).unwrap();
        }),
        ("word", 2, 8, |a, skip| {
            a.movzx(eax, word_ptr(esi)).unwrap();
            a.mov(word_ptr(edi), ax).unwrap();
            a.cmp(ax, bx).unwrap();
            a.je(skip).unwrap();
            a.mov(dx, ax).unwrap();
        }),
        ("byte", 1, 16, |a, skip| {
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.mov(byte_ptr(edi), al).unwrap();
            a.cmp(al, bl).unwrap();
            a.je(skip).unwrap();
            a.mov(dl, al).unwrap();
        }),
        ("stored word", 2, 8, |a, skip| {
            a.movzx(eax, word_ptr(esi)).unwrap();
            a.cmp(ax, bx).unwrap();
            a.je(skip).unwrap();
            a.mov(edx, eax).unwrap();
            a.mov(word_ptr(edi), ax).unwrap();
        }),
        ("stored byte", 1, 16, |a, skip| {
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.cmp(al, bl).unwrap();
            a.je(skip).unwrap();
            a.mov(edx, eax).unwrap();
            a.mov(byte_ptr(edi), al).unwrap();
        }),
    ];
    for keyed in SETS {
        let (name, width, lanes, _) = keyed;
        for down in [false, true] {
            let image = keyed_image(keyed, down);
            let count = 640 / width;
            for at in 0..2 * u32::from(lanes) {
                let mut data = 0x00ff_00ffu32.to_le_bytes().repeat(1024);
                let at = 320 + (at * width) as usize;
                data[at..at + width as usize]
                    .copy_from_slice(&0x7654_3210u32.to_le_bytes()[..width as usize]);
                let mut cpu = keyed_state(count);
                if down {
                    cpu.regs[6] += (count - 1) * width;
                    cpu.regs[7] += (count - 1) * width;
                }
                let context = format!("{name}, down {down} at {at}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    m.write(DATA, &data).unwrap();
                });
                trial.live.native.as_mut().unwrap().count_resident_entries = true;
                vector_install(&mut trial, cpu, lanes);
                assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
                trial.same_state();
                let counts = trial.live.native.as_ref().unwrap().span_counts(image.head);
                assert!(counts[3] > 0, "{}: {counts:?}", trial.context);
            }
        }
    }
}

/// Each step uses the last value twice. A walk of every path would not end.
// spec: A64-OPT-10
#[test]
fn vector_recognition_visits_shared_values_once() {
    let loops: [Keyed; 2] = [
        ("sums of one value", 4, 0, |a, _| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            for _ in 0..48 {
                a.lea(eax, dword_ptr(eax + eax * 2)).unwrap();
                a.and(eax, ebx).unwrap();
            }
            a.mov(dword_ptr(edi), eax).unwrap();
        }),
        ("conditional exchanges", 4, 0, |a, _| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            for bit in 0..24 {
                let mut next = a.create_label();
                a.test(eax, 1 << bit).unwrap();
                a.jz(next).unwrap();
                a.mov(ebp, ebx).unwrap();
                a.mov(ebx, edx).unwrap();
                a.mov(edx, ebp).unwrap();
                a.set_label(&mut next).unwrap();
            }
            a.mov(dword_ptr(edi), ebx).unwrap();
        }),
    ];
    for keyed in loops {
        let image = keyed_image(keyed, false);
        let cpu = keyed_state(100);
        let mut trial = Trial::new(&image, &cpu, keyed.0, &[], |m| {
            m.write(DATA, &vector_data(9)).unwrap();
        });
        trial.try_install_at(cpu);
        assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
        trial.same_state();
    }
}

// spec: A64-OPT-10
#[test]
fn vector_keyed_copies_decline_what_a_strip_cannot_store() {
    let declined: [Keyed; 10] = [
        ("a read of what one of two stores wrote", 4, 0, |a, skip| {
            let mut other = a.create_label();
            let mut read = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.je(other).unwrap();
            a.cmp(eax, 0x8000_0000u32).unwrap();
            a.jb(read).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.set_label(&mut read).unwrap();
            a.mov(edx, dword_ptr(edi)).unwrap();
            a.jmp(skip).unwrap();
            a.set_label(&mut other).unwrap();
            a.mov(edx, eax).unwrap();
            a.mov(dword_ptr(edi), ebx).unwrap();
        }),
        ("two stores on one path", 4, 0, |a, skip| {
            let mut second = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.je(second).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.set_label(&mut second).unwrap();
            a.cmp(eax, 0x8000_0000u32).unwrap();
            a.jb(skip).unwrap();
            a.mov(dword_ptr(edi), ebx).unwrap();
        }),
        ("a store that every path overwrites", 4, 0, |a, _| {
            let mut over = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.je(over).unwrap();
            a.mov(dword_ptr(edi), ebx).unwrap();
            a.set_label(&mut over).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        }),
        ("a hash of some pixels", 4, 0, |a, skip| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.jne(skip).unwrap();
            a.imul_3(edx, edx, 31).unwrap();
            a.add(edx, eax).unwrap();
        }),
        ("a hash that adds some pixels", 4, 0, |a, _| {
            let mut other = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.jne(other).unwrap();
            a.add(edx, eax).unwrap();
            a.set_label(&mut other).unwrap();
            a.imul_3(edx, edx, 31).unwrap();
        }),
        ("a sum that turns", 4, 0, |a, _| {
            a.add(edx, dword_ptr(esi)).unwrap();
            a.rol(edx, 1).unwrap();
        }),
        ("a sum under exclusive or", 4, 0, |a, _| {
            a.add(edx, dword_ptr(esi)).unwrap();
            a.xor(edx, dword_ptr(esi + 4)).unwrap();
        }),
        ("a sum of its own value", 4, 0, |a, _| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.and(eax, edx).unwrap();
            a.add(edx, eax).unwrap();
        }),
        ("a sum that starts over", 4, 0, |a, skip| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.add(edx, eax).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.jne(skip).unwrap();
            a.xor(edx, edx).unwrap();
        }),
        ("one cell for every pixel", 4, 0, |a, skip| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cmp(eax, ebx).unwrap();
            a.je(skip).unwrap();
            a.mov(dword_ptr(ebp), eax).unwrap();
        }),
    ];
    for keyed in declined {
        let image = keyed_image(keyed, false);
        let mut cpu = keyed_state(200);
        cpu.regs[5] = RESULTS;
        let mut trial = Trial::new(&image, &cpu, keyed.0, &[], |m| {
            m.write(DATA, &keyed_data(keyed)).unwrap();
        });
        let compiled = crate::jit_map::collect_vectorized(|| assert!(trial.try_install_at(cpu)));
        assert!(compiled.is_empty(), "{}: {compiled:?}", trial.context);
        assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
        trial.same_state();
    }
}

/// A pixel that skips may lie in a page the loop cannot write.
// spec: A64-OPT-10, A64-MEM-5
#[test]
fn vector_keyed_copies_take_only_the_faults_of_their_stores() {
    let boundary = SPECIAL + HOST_PAGE as u32;
    for keyed in KEYED.into_iter().filter(|keyed| keyed.0.ends_with("key")) {
        let (name, width, ..) = keyed;
        let image = keyed_image(keyed, false);
        let count = 640 / width;
        for ahead in [0, 16, 256, 600] {
            for stores in [false, true] {
                let mut data = keyed_data(keyed);
                // Past the boundary only the key, up to a last pixel.
                for pixel in data[ahead as usize..640].chunks_exact_mut(width as usize) {
                    pixel.copy_from_slice(&0x00ff_00ffu32.to_le_bytes()[..width as usize]);
                }
                if stores {
                    data[639] ^= 0x55;
                }
                let mut cpu = keyed_state(count);
                cpu.regs[7] = boundary - ahead;
                let context = format!("{name}, {ahead} bytes ahead, stores {stores}");
                let extra = [(SPECIAL, HOST_PAGE)];
                let mut trial = Trial::new(&image, &cpu, context, &extra, |m| {
                    m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
                    m.protect(boundary, HOST_PAGE, READ).unwrap();
                    m.write(DATA, &data).unwrap();
                });
                assert!(trial.try_install_at(cpu), "{}", trial.context);
                let outcome = trial.live.run(trial.stop, 30_000).unwrap();
                assert_eq!(outcome, trial.reference.run(trial.stop, 30_000).unwrap());
                assert_eq!(matches!(outcome, RunOutcome::WriteFault { .. }), stores);
                trial.same_state();
                assert_eq!(trial.live.state.fuel, trial.reference.state.fuel);
                trial.same_position_and_memory(0, true);
            }
        }
    }
}

// spec: A64-OPT-10
#[test]
fn vector_signed_bound_in_a_frame_cell() {
    let image = Image::loop_body(|a, head, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(eax, 71).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.inc(esi).unwrap();
        a.inc(edi).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esp + 4)).unwrap();
        a.jl(head).unwrap();
    });
    let cpu = initial((-100i32) as u32);
    let data = vector_data(1277);
    let mut trial = Trial::new(&image, &cpu, "signed frame bound", &[], |m| {
        m.write(DATA, &data).unwrap();
        m.write(FRAME + 4, &(-29i32).to_le_bytes()).unwrap();
    });
    vector_install(&mut trial, cpu, 16);
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
}

// spec: A64-OPT-10
#[test]
fn vector_declines_a_loop_carried_reduction() {
    let image = Image::loop_body(|a, head, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.rol(ebx, 5).unwrap();
        a.add(ebx, eax).unwrap();
        a.mov(byte_ptr(edi), bl).unwrap();
        a.inc(esi).unwrap();
        a.inc(edi).unwrap();
        latch(a, head);
    });
    let cpu = initial(61);
    let data = vector_data(1833);
    let mut trial = Trial::new(&image, &cpu, "loop-carried reduction", &[], |m| {
        m.write(DATA, &data).unwrap();
    });
    let compiled = crate::jit_map::collect_vectorized(|| assert!(trial.try_install_at(cpu)));
    assert!(compiled.is_empty());
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
}

// spec: A64-OPT-10, A64-MEM-4
#[test]
fn vector_read_falls_back_on_unreadable_host_page_neighbor() {
    let image = vector_image(1);
    let data = vector_data(1913);
    let mut cpu = initial(64);
    cpu.regs[6] = SPECIAL;
    let mut trial = Trial::new(
        &image,
        &cpu,
        "mixed host page vector read",
        &[(SPECIAL, PAGE_SIZE)],
        |m| {
            m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
            m.write(SPECIAL, &data[..64]).unwrap();
            if HOST_PAGE > PAGE_SIZE {
                m.protect(SPECIAL + PAGE_SIZE as u32, PAGE_SIZE, 0).unwrap();
            }
        },
    );
    vector_install(&mut trial, cpu, 16);
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    trial.compare_epilogue();
}

// spec: A64-OPT-2, A64-OPT-10
#[test]
fn post_review_xor_flags_and_f32_strip_fistp_precision_match_reference() {
    // 1) P1 repro: constant-known non-zero XOR must set ZF=0, not ZF=1.
    let xor_loop = Image::loop_body(|a, head, _| {
        let mut skip = a.create_label();
        a.mov(eax, 1).unwrap();
        a.xor(eax, 2).unwrap(); // 3 != 0 -> ZF must be 0
        a.je(skip).unwrap();
        a.inc(ebx).unwrap();
        a.set_label(&mut skip).unwrap();
        let mut skip2 = a.create_label();
        a.mov(eax, 2).unwrap();
        a.xor(eax, 2).unwrap(); // 0 == 0 -> ZF must be 1
        a.je(skip2).unwrap();
        a.add(ebx, 100).unwrap();
        a.set_label(&mut skip2).unwrap();
        latch(a, head);
    });
    let mut state = initial(12);
    state.regs[3] = 0; // ebx = 0
    let mut trial = Trial::new(&xor_loop, &state, "known non-zero XOR flags", &[], |_| {});
    assert!(trial.try_install_at(state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    assert_eq!(trial.live.state.regs[3], 12);

    // 2) P1 repro: PC=24/53 loop loading an invariant stack-slot f64 (16777217.0,
    // 16777219.0, 1.5 - f32::EPSILON/4) and storing via FISTP m32 must not
    // narrow to .4s without proving binary32 exactness.
    let fistp_loop = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esp + 0x10)).unwrap();
        a.fistp(dword_ptr(edi)).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    for pc_ctrl in [0x003fu16, 0x023fu16] {
        let mut fp_state = initial(33);
        fp_state.x87.control = pc_ctrl;
        fp_state.x87.status = 0x20;
        for (value, expected) in [
            (16_777_217.0f64, 16_777_217i32),
            (16_777_219.0f64, 16_777_219i32),
            (1.5 - f64::from(f32::EPSILON) / 4.0, 1i32),
        ] {
            let mut trial = Trial::new(
                &fistp_loop,
                &fp_state,
                "invariant stack f64 -> FISTP m32 (inexact f32)",
                &[],
                |m| {
                    m.write(FRAME + 0x10, &value.to_le_bytes()).unwrap();
                },
            );
            assert!(trial.try_install_at(fp_state.clone()));
            assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
            assert_eq!(
                trial.live.native.as_ref().unwrap().vector_strips(),
                0,
                "inexact-f32 invariant f64 ({value}) must bail before committing any .4s strip"
            );
            let mut out = [0u8; 4];
            trial.live.memory.read_into(OUTPUT, &mut out).unwrap();
            assert_eq!(i32::from_le_bytes(out), expected);
        }

        // Same loop with binary32-exact invariant f64 (42.0) completes .4s strips.
        let mut trial = Trial::new(
            &fistp_loop,
            &fp_state,
            "invariant stack f64 42.0 -> FISTP m32",
            &[],
            |m| {
                m.write(FRAME + 0x10, &42.0f64.to_le_bytes()).unwrap();
            },
        );
        assert!(trial.try_install_at(fp_state));
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
        assert_eq!(trial.live.native.as_ref().unwrap().vector_strips(), 8);
        let mut out = [0u8; 4];
        trial.live.memory.read_into(OUTPUT, &mut out).unwrap();
        assert_eq!(i32::from_le_bytes(out), 42);
    }
}

// spec: A64-OPT-4, A64-OPT-5, A64-OPT-6, A64F-FP-5
#[test]
fn track_d_resident_x87_extended_admission_and_ssa_validation() {
    // 1) Pure `+ −` DAG with `Op::FpValidate` runs hot in resident mode on normal
    // values and exact zeros, and rolls back cleanly on overflow/NaN.
    let dag_loop = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fadd(qword_ptr(esi + 8)).unwrap();
        a.fsub(qword_ptr(esi + 16)).unwrap();
        a.fadd(qword_ptr(esi + 24)).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        // Leave +0 in the popped register: native forms do not keep the
        // stale value of an empty x87 register.
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let mut state = initial(4);
    state.x87.control = 0x027f;
    state.x87.status = 0x20;
    let mut trial = Trial::new(&dag_loop, &state, "resident FpValidate DAG", &[], |m| {
        let rows = [
            [1.0f64, 2.0, 0.5, 3.0],
            [4.0, 1.0, 5.0, 0.0], // exact 0.0 sink
            [-2.5, 7.5, 1.25, 0.25],
            [10.0, -10.0, 0.0, 0.0], // exact 0.0 sink
        ];
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                m.write(DATA + (r * 4 + c) as u32 * 8, &v.to_le_bytes())
                    .unwrap();
            }
        }
    });
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    let native = trial.live.native.as_ref().unwrap();
    assert!(native.resident_arrivals(dag_loop.head).unwrap() > 0);
    assert_eq!(native.diagnostics.resident_cold_exits, 0);

    // Overflow in row 2 triggers cold recovery and matches Tier-0 exactly.
    let mut trial_ovf = Trial::new(
        &dag_loop,
        &state,
        "resident FpValidate overflow rollback",
        &[],
        |m| {
            let rows = [
                [1.0f64, 2.0, 0.5, 3.0],
                [1e308, 1e308, 0.0, 1.0],
                [2.0, 3.0, 1.0, 4.0],
                [5.0, 6.0, 7.0, 8.0],
            ];
            for (r, row) in rows.iter().enumerate() {
                for (c, v) in row.iter().enumerate() {
                    m.write(DATA + (r * 4 + c) as u32 * 8, &v.to_le_bytes())
                        .unwrap();
                }
            }
        },
    );
    assert!(trial_ovf.try_install_at(state.clone()));
    assert_eq!(trial_ovf.compare(4096).0, RunOutcome::ReachedStop);

    // 2) Resident loop with fcom+fnstsw+sahf fold, fcomi+fcmovb, fsqrt, frndint, fxam,
    // PC64 exact, and directed rounding (RD).
    let x87_loop = Image::loop_body(|a, head, _| {
        let mut not_less = a.create_label();
        a.fld(qword_ptr(esi)).unwrap();
        a.fsqrt().unwrap();
        a.frndint().unwrap();
        a.fld(qword_ptr(esi + 8)).unwrap();
        a.fcomi(st0, st1).unwrap();
        a.fcmovb(st0, st1).unwrap();
        a.fcom_2(st0, st1).unwrap();
        a.fnstsw(ax).unwrap();
        a.sahf().unwrap();
        a.jae(not_less).unwrap();
        a.inc(ebx).unwrap();
        a.set_label(&mut not_less).unwrap();
        a.fxam().unwrap();
        a.fnstsw(ax).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.fstp(qword_ptr(edi + 8)).unwrap();
        a.fstp(st0).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
        // Zero popped empty x87 slots so Trial::same_state compares identical raw bytes.
        a.fldz().unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fstp(st0).unwrap();
    });
    for control in [0x027fu16, 0x067f, 0x037f] {
        let mut st = initial(4);
        st.x87.control = control;
        st.x87.status = 0x20;
        let mut trial = Trial::new(
            &x87_loop,
            &st,
            format!("resident x87 extended ctrl={control:#x}"),
            &[],
            |m| {
                // Perfect squares keep PC64 exact while testing all ops.
                for (i, (x, y)) in [(4.0f64, 1.0f64), (9.0, 5.0), (16.0, 2.0), (25.0, 6.0)]
                    .into_iter()
                    .enumerate()
                {
                    m.write(DATA + i as u32 * 16, &x.to_le_bytes()).unwrap();
                    m.write(DATA + i as u32 * 16 + 8, &y.to_le_bytes()).unwrap();
                }
            },
        );
        assert!(trial.try_install_at(st.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        assert!(native.resident_arrivals(x87_loop.head).unwrap() > 0);
        assert_eq!(native.diagnostics.resident_cold_exits, 0);
    }
}

// spec: A64-OPT-4, A64-OPT-6, A64F-FP-5
#[test]
fn track_d_resident_sse_packed_fp_minmax_sqrt_cvt_and_sticky_key() {
    let sse_loop = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
        a.addps(xmm0, xmm1).unwrap();
        a.minps(xmm0, xmm1).unwrap();
        a.sqrtps(xmm0, xmm0).unwrap();
        a.cvtps2pd(xmm2, xmm0).unwrap();
        a.maxsd(xmm2, xmm2).unwrap();
        a.cvtpd2ps(xmm3, xmm2).unwrap();
        a.ucomiss(xmm3, xmm1).unwrap();
        a.setb(al).unwrap();
        a.cvtss2si(edx, xmm3).unwrap();
        a.cvtsd2si(ebp, xmm2).unwrap();
        a.movups(xmmword_ptr(edi), xmm3).unwrap();
        a.mov(dword_ptr(edi + 16), edx).unwrap();
        a.mov(dword_ptr(edi + 20), ebp).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 32).unwrap();
        latch(a, head);
    });
    let mut compile_state = initial(4);
    compile_state.mxcsr = 0x1fa0;
    let init_data = |m: &mut adv_cpu_core::Memory| {
        for r in 0..4u32 {
            let base = DATA + r * 32;
            for c in 0..4u32 {
                let x = (r + c + 1) as f32;
                let y = (r + c + 2) as f32 * 2.0;
                m.write(base + c * 4, &x.to_le_bytes()).unwrap();
                m.write(base + 16 + c * 4, &y.to_le_bytes()).unwrap();
            }
        }
    };
    // Verify resident execution + MXCSR sticky flag reuse across IE/DE/ZE/OE/UE.
    for mxcsr in [0x1fa0u32, 0x1fa1, 0x1fa2, 0x1fbf] {
        let mut run_state = compile_state.clone();
        run_state.mxcsr = mxcsr;
        let mut trial = Trial::new(
            &sse_loop,
            &run_state,
            format!("resident SSE extended mxcsr={mxcsr:#x}"),
            &[],
            init_data,
        );
        assert!(trial.try_install_at(compile_state.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        assert!(
            native.resident_arrivals(sse_loop.head).unwrap() > 0,
            "sticky mxcsr={mxcsr:#x} must reuse the single compiled resident version"
        );
        assert_eq!(native.diagnostics.resident_cold_exits, 0);
    }
}

// spec: A64-OPT-4, A64-OPT-5, A64-OPT-6, A64F-FP-5
#[test]
fn track_d_resident_edge_cases_two_diff_sqrtss_narrow_and_afp_coherence() {
    // 1) PC64 `fsub` (exact + inexact bail) and directed-rounding `fsub` C1 via `fnstsw ax`.
    let x87_sub = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fsub(qword_ptr(esi + 8)).unwrap();
        a.fnstsw(ax).unwrap();
        a.mov(word_ptr(edi + 8), ax).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    for (control, pairs) in [
        (0x037fu16, [(5.5f64, 2.25f64), (1.0, 2.0f64.powi(-54))]), // PC64 exact + inexact
        (0x067f, [(1.0, 0.3), (-1.0, 0.3)]),                       // RD fsub C1 (0 vs 1)
        (0x0a7f, [(1.0, 0.3), (-1.0, 0.3)]),                       // RU fsub C1 (1 vs 0)
    ] {
        let mut state = initial(2);
        state.x87.control = control;
        state.x87.status = 0x20;
        let mut trial = Trial::new(
            &x87_sub,
            &state,
            format!("x87 fsub control={control:#06x}"),
            &[],
            |m| {
                for (i, &(x, y)) in pairs.iter().enumerate() {
                    let base = DATA + i as u32 * 16;
                    m.write(base, &x.to_le_bytes()).unwrap();
                    m.write(base + 8, &y.to_le_bytes()).unwrap();
                }
            },
        );
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }

    // 2) Scalar `sqrtss` with subnormal and `+Inf` inputs (exact `MXCSR.DE` and result).
    let sqrt_ss = Image::loop_body(|a, head, _| {
        a.movss(xmm0, dword_ptr(esi)).unwrap();
        a.sqrtss(xmm0, xmm0).unwrap();
        a.movss(dword_ptr(edi), xmm0).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
    });
    for (name, vals) in [
        ("sqrtss subnormal", [4.0f32, f32::from_bits(1)]),
        ("sqrtss +inf", [9.0f32, f32::INFINITY]),
    ] {
        let mut state = initial(2);
        state.mxcsr = 0x1fa0;
        let mut trial = Trial::new(&sqrt_ss, &state, name, &[], |m| {
            for (i, v) in vals.iter().enumerate() {
                m.write(DATA + i as u32 * 4, &v.to_le_bytes()).unwrap();
            }
        });
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }

    // 3) `cvtsd2ss` & `cvtpd2ps` tininess-before-rounding (`exp == 1` boundary sets MXCSR.UE).
    let narrow_ue = Image::loop_body(|a, head, _| {
        a.movupd(xmm0, xmmword_ptr(esi)).unwrap();
        a.cvtsd2ss(xmm1, xmm0).unwrap();
        a.cvtpd2ps(xmm2, xmm0).unwrap();
        a.movss(dword_ptr(edi), xmm1).unwrap();
        a.movups(xmmword_ptr(edi + 16), xmm2).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 32).unwrap();
        latch(a, head);
    });
    // Just below f32::MIN_POSITIVE; rounds up to f32::MIN_POSITIVE (exp == 1) and raises UE.
    let tiny_boundary = f64::from(f32::MIN_POSITIVE) * (1.0 - 2.0f64.powi(-25));
    let mut state = initial(2);
    state.mxcsr = 0x1fa0;
    let mut trial = Trial::new(&narrow_ue, &state, "narrow exp==1 UE", &[], |m| {
        for (i, (x, y)) in [(1.5f64, 2.5f64), (tiny_boundary, tiny_boundary)]
            .iter()
            .enumerate()
        {
            let base = DATA + i as u32 * 16;
            m.write(base, &x.to_le_bytes()).unwrap();
            m.write(base + 8, &y.to_le_bytes()).unwrap();
        }
    });
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);

    // 4) Mixed AFP SSE + x87: x87 divide-by-zero/inexact/underflow must NOT leak into MXCSR,
    // while SSE subnormal input MUST update MXCSR.DE.
    let mixed_sse_x87 = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
        a.addps(xmm0, xmm1).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        // x87 division by small value (sets host FPSR.IXC/OFC/etc. when x87 runs).
        a.fld(qword_ptr(esi + 32)).unwrap();
        a.fdiv(qword_ptr(esi + 40)).unwrap();
        a.fstp(qword_ptr(edi + 16)).unwrap();
        a.add(esi, 48).unwrap();
        a.add(edi, 32).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    for (name, subnormal_sse, x87_rhs) in [
        ("mixed normal SSE + x87 div-by-zero", false, 0.0f64),
        ("mixed subnormal SSE + x87 div", true, 3.0f64),
    ] {
        let mut state = initial(2);
        state.mxcsr = 0x1fa0;
        state.x87.status = 0x20;
        let mut trial = Trial::new(&mixed_sse_x87, &state, name, &[], |m| {
            for r in 0..2u32 {
                let base = DATA + r * 48;
                let s0 = if subnormal_sse && r == 1 {
                    f32::from_bits(1)
                } else {
                    1.5f32
                };
                for c in 0..4u32 {
                    m.write(base + c * 4, &s0.to_le_bytes()).unwrap();
                    m.write(base + 16 + c * 4, &2.0f32.to_le_bytes()).unwrap();
                }
                m.write(base + 32, &1.0f64.to_le_bytes()).unwrap();
                let rhs = if r == 1 { x87_rhs } else { 2.0f64 };
                m.write(base + 40, &rhs.to_le_bytes()).unwrap();
            }
        });
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    }

    // 5) AFP SSE + `stmxcsr` coherence: `stmxcsr` must observe DE raised by earlier `addps`.
    let sse_stmxcsr = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
        a.addps(xmm0, xmm1).unwrap();
        a.stmxcsr(dword_ptr(edi + 16)).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 32).unwrap();
        latch(a, head);
    });
    let mut state = initial(2);
    state.mxcsr = 0x1fa0;
    let mut trial = Trial::new(&sse_stmxcsr, &state, "SSE addps + stmxcsr DE", &[], |m| {
        for r in 0..2u32 {
            let base = DATA + r * 32;
            let x = if r == 1 { f32::from_bits(1) } else { 1.25f32 };
            for c in 0..4u32 {
                m.write(base + c * 4, &x.to_le_bytes()).unwrap();
                m.write(base + 16 + c * 4, &2.5f32.to_le_bytes()).unwrap();
            }
        }
    });
    assert!(trial.try_install_at(state.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
}

// spec: A64-OPT-4, A64-OPT-5, A64-OPT-6
#[test]
fn wave2c_strip_hoist_unroll2_all_tails_aos_ld1r_fmul_elem_and_fcmp_zero() {
    // 1) Hoisted FpNeg/FpAbs + LD1R (stride==0 [ebx]) + by-element FMUL across
    // ALL remainder lengths n = 1..=17 (plus 24, 31, 32, 33), plus mid-pair bailout.
    let f32_hoist_unroll = Image::loop_body(|a, head, _| {
        a.fld(dword_ptr(esi)).unwrap();
        a.fabs().unwrap();
        a.fchs().unwrap();
        a.fmul_2(st0, st1).unwrap();
        a.fadd(dword_ptr(ebx)).unwrap();
        a.fstp(dword_ptr(edi)).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut base_state = initial(16);
    base_state.regs[3] = DATA + 0x400; // ebx = broadcast scalar address
    base_state.x87.control = 0x003f; // PC=24, nearest
    base_state.x87.status = 0x20;
    base_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(1.75f32)));

    let init_f32 = |m: &mut adv_cpu_core::Memory| {
        m.write(DATA + 0x400, &2.5f32.to_le_bytes()).unwrap();
        for i in 0..40u32 {
            let v = match i {
                0 => -0.0f32,
                1 => 0.0f32,
                _ => (i as f32 - 15.5) * 0.625,
            };
            m.write(DATA + i * 4, &v.to_le_bytes()).unwrap();
        }
    };
    for n in (1u32..=17).chain([24, 31, 32, 33]) {
        let mut st = base_state.clone();
        st.regs[1] = n;
        let mut trial = Trial::new(
            &f32_hoist_unroll,
            &st,
            format!("f32 hoist+unroll2 n={n}"),
            &[],
            init_f32,
        );
        assert!(trial.try_install_at(base_state.clone()));
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        assert_eq!(native.diagnostics.resident_cold_exits, 0);
        if n >= 12 {
            assert!(
                native.vector_strips() >= 1,
                "expected vector strips for n={n}"
            );
        }
    }

    // Mid-pair bailout: subnormal in strip 0 (even) AND NaN in strip 3 (odd) both recover cleanly.
    for (bad_idx, bad_bits, label) in [
        (2u32, 1u32, "strip 0 (even) subnormal bail"),
        (13u32, 0x7fc0_0001u32, "strip 3 (odd) qNaN bail"),
    ] {
        let mut st = base_state.clone();
        st.regs[1] = 24;
        let mut trial = Trial::new(&f32_hoist_unroll, &st, label, &[], |m| {
            init_f32(m);
            m.write(DATA + bad_idx * 4, &bad_bits.to_le_bytes())
                .unwrap();
        });
        assert!(trial.try_install_at(base_state.clone()));
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    }

    // f64 2x unroll across all remainder lengths n = 1..=15.
    let f64_unroll = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fabs().unwrap();
        a.fchs().unwrap();
        a.fmul_2(st0, st1).unwrap();
        a.fadd(qword_ptr(ebx)).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut d_state = initial(15);
    d_state.regs[3] = DATA + 0x400;
    d_state.x87.control = 0x023f; // PC=53
    d_state.x87.status = 0x20;
    d_state
        .x87
        .push(adv_cpu_core::floating::fast::extended(1.375));
    let init_f64 = |m: &mut adv_cpu_core::Memory| {
        m.write(DATA + 0x400, &(-3.25f64).to_le_bytes()).unwrap();
        for i in 0..20u32 {
            let v = if i == 0 {
                -0.0f64
            } else {
                (i as f64 - 7.5) * 1.125
            };
            m.write(DATA + i * 8, &v.to_le_bytes()).unwrap();
        }
    };
    for n in 1u32..=15 {
        let mut st = d_state.clone();
        st.regs[1] = n;
        let mut trial = Trial::new(
            &f64_unroll,
            &st,
            format!("f64 hoist+unroll2 n={n}"),
            &[],
            init_f64,
        );
        assert!(trial.try_install_at(d_state.clone()));
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
    }

    // 2) AoS 2-channel (LD2), 3-channel out-of-order (LD3), and 4-channel (LD4) float strips.
    for (channels, offsets) in [
        (2u32, vec![0i32, 4]),
        (3u32, vec![8, 0, 4]),
        (4u32, vec![0, 4, 8, 12]),
    ] {
        let stride = (channels * 4) as i32;
        let aos_loop = Image::loop_body(|a, head, _| {
            a.fld(dword_ptr(esi + offsets[0])).unwrap();
            for &off in &offsets[1..] {
                a.fadd(dword_ptr(esi + off)).unwrap();
            }
            a.fstp(dword_ptr(edi)).unwrap();
            a.add(esi, stride).unwrap();
            a.add(edi, 4).unwrap();
            latch(a, head);
            a.fldz().unwrap();
            a.fstp(st0).unwrap();
        });
        let mut st = initial(19);
        st.x87.control = 0x003f;
        st.x87.status = 0x20;
        let mut trial = Trial::new(
            &aos_loop,
            &st,
            format!("AoS LD{channels} f32 strip"),
            &[],
            |m| {
                for i in 0..19u32 {
                    for c in 0..channels {
                        let v = (i as f32 + 1.0) * 0.5 + c as f32 * 0.25;
                        m.write(DATA + (i * channels + c) * 4, &v.to_le_bytes())
                            .unwrap();
                    }
                }
            },
        );
        assert!(trial.try_install_at(st.clone()));
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        assert!(
            native.vector_strips() >= 3,
            "AoS LD{channels} should execute vectorized strips"
        );
        assert_eq!(native.diagnostics.resident_cold_exits, 0);
    }

    // 3) FCMP #0.0 differential test: ftst + ucomisd against +0.0 across signs and qNaN.
    let fcmp_zero_loop = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.ftst().unwrap();
        a.fnstsw(ax).unwrap();
        a.fstp(st0).unwrap();
        a.mov(word_ptr(edi), ax).unwrap();
        a.xorpd(xmm1, xmm1).unwrap();
        a.movsd_2(xmm0, qword_ptr(esi)).unwrap();
        a.ucomisd(xmm0, xmm1).unwrap();
        a.sete(byte_ptr(edi + 4)).unwrap();
        a.setp(byte_ptr(edi + 5)).unwrap();
        a.setb(byte_ptr(edi + 6)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let mut cmp_state = initial(5);
    cmp_state.x87.control = 0x023f;
    cmp_state.x87.status = 0x20;
    cmp_state.mxcsr = 0x1fa0;
    let cmp_vals = [
        -2.5f64,
        -0.0,
        0.0,
        3.25,
        f64::from_bits(0x7ff8_0000_0000_0001),
    ];
    let mut trial = Trial::new(&fcmp_zero_loop, &cmp_state, "FCMP #0.0", &[], |m| {
        for (i, v) in cmp_vals.iter().enumerate() {
            m.write(DATA + i as u32 * 8, &v.to_le_bytes()).unwrap();
        }
    });
    assert!(trial.try_install_at(cmp_state));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
}

// spec: A64-OPT-4, A64-OPT-5, A64-OPT-6
#[test]
fn wave2c_pow2_div_to_mul_and_exact_int_reduction_vs_general_float() {
    // 1) Proved pow2 div->mul on bounded u8 / 4.0 and unproved general f64 / 2.0 with
    // subnormal/overflow boundary values.
    let proved_div = Image::loop_body(|a, head, _| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.mov(dword_ptr(esp + 0x10), eax).unwrap();
        a.fild(dword_ptr(esp + 0x10)).unwrap();
        a.fld1().unwrap();
        a.fadd_2(st0, st0).unwrap();
        a.fadd_2(st0, st0).unwrap();
        a.fdivp(st1, st0).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.inc(esi).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fstp(st0).unwrap();
    });
    let mut st = initial(16);
    st.x87.control = 0x023f;
    st.x87.status = 0x20;
    let mut trial = Trial::new(&proved_div, &st, "proved pow2 div->mul", &[], |m| {
        for i in 0..16u32 {
            let b = if i == 0 {
                0u8
            } else {
                (i as u8).wrapping_mul(17)
            };
            m.write(DATA + i, &[b]).unwrap();
        }
    });
    assert!(trial.try_install_at(st.clone()));
    assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);

    let unproved_div = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fld1().unwrap();
        a.fadd_2(st0, st0).unwrap(); // 2.0
        a.fdivp(st1, st0).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fstp(st0).unwrap();
    });
    let mut edge_st = initial(4);
    edge_st.x87.control = 0x023f;
    edge_st.x87.status = 0x20;
    let edge_vals = [
        4.0f64,
        f64::MIN_POSITIVE, // / 2.0 underflows to subnormal -> UE
        f64::from_bits(1), // subnormal input -> DE + UE
        -f64::MIN_POSITIVE,
    ];
    let mut trial = Trial::new(
        &unproved_div,
        &edge_st,
        "unproved f64 / 2.0 edges",
        &[],
        |m| {
            for (i, v) in edge_vals.iter().enumerate() {
                m.write(DATA + i as u32 * 8, &v.to_le_bytes()).unwrap();
            }
        },
    );
    assert!(trial.try_install_at(edge_st));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);

    // 2) Exact-integer reduction vectorization (`sum += (double)i32[i]`) across
    // trip counts and initial accumulators (0.0, -0.0, non-integer 0.5 bail, large 1e16 bail).
    let int_red = Image::loop_body(|a, head, _| {
        a.fild(dword_ptr(esi)).unwrap();
        a.faddp(st1, st0).unwrap();
        a.add(esi, 4).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let init_i32 = |m: &mut adv_cpu_core::Memory| {
        for i in 0..40u32 {
            let v: i32 = if i % 5 == 0 {
                0
            } else {
                (i as i32 - 17) * 1021
            };
            m.write(DATA + i * 4, &v.to_le_bytes()).unwrap();
        }
    };
    for (n, init_val, expect_vec) in [
        (1u32, 0.0f64, false),
        (2, 0.0, false),
        (3, 0.0, true),
        (7, 0.0, true),
        (16, -0.0, true),
        (33, 42.0, true),
        (16, 0.5, false),  // non-integer init -> runtime preheader bail
        (16, 1e16, false), // out-of-range init -> runtime preheader bail
    ] {
        let mut r_st = initial(n);
        r_st.x87.control = 0x023f;
        r_st.x87.status = 0x20;
        r_st.x87
            .push(adv_cpu_core::floating::fast::extended(init_val));
        let mut trial = Trial::new(
            &int_red,
            &r_st,
            format!("exact-int reduction n={n} init={init_val:?}"),
            &[],
            init_i32,
        );
        assert!(trial.try_install_at(r_st.clone()));
        assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
        let strips = trial.live.native.as_ref().unwrap().vector_strips();
        if expect_vec {
            assert!(
                strips > 0,
                "expected vectorized exact-int reduction for n={n} init={init_val:?}"
            );
        } else {
            assert_eq!(
                strips, 0,
                "expected scalar fallback for n={n} init={init_val:?}"
            );
        }
    }

    // 3) General float reduction MUST NOT be reassociated: cancellation-sensitive input.
    let float_red = Image::loop_body(|a, head, _| {
        a.fadd(qword_ptr(esi)).unwrap();
        a.add(esi, 8).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
    });
    let mut f_st = initial(8);
    f_st.x87.control = 0x023f;
    f_st.x87.status = 0x20;
    f_st.x87.push(adv_cpu_core::floating::fast::extended(0.0));
    let cancel_vals = [1e16f64, 1.0, -1e16, 1.0, 1e16, 1.0, -1e16, 1.0];
    let mut trial = Trial::new(
        &float_red,
        &f_st,
        "general float reduction order",
        &[],
        |m| {
            for (i, v) in cancel_vals.iter().enumerate() {
                m.write(DATA + i as u32 * 8, &v.to_le_bytes()).unwrap();
            }
        },
    );
    assert!(trial.try_install_at(f_st));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    assert_eq!(
        trial.live.native.as_ref().unwrap().vector_strips(),
        0,
        "general float reduction must never vectorize/reassociate"
    );
}

// spec: A64-MEM-1, A64-OPT-4, A64-OPT-5, A64-OPT-6
#[test]
fn wave2c_a64_mem1_guard_band_folding_ldp_stp_wraparound_and_compact() {
    // 1) Contiguous LDP/STP + positive and negative immediate displacements.
    let mem_pairs = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(edx, dword_ptr(esi + 4)).unwrap();
        a.add(eax, dword_ptr(esi - 4)).unwrap();
        a.add(edx, dword_ptr(esi + 8)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.mov(dword_ptr(edi + 4), edx).unwrap();
        a.mov(dword_ptr(edi + 8), eax).unwrap();
        a.mov(dword_ptr(edi + 12), edx).unwrap();
        a.add(esi, 12).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    let mut st = initial(8);
    st.regs[6] = DATA + 16; // esi starts at +16 so [esi - 4] is valid
    let init_pairs = |m: &mut adv_cpu_core::Memory| {
        for i in 0..64u32 {
            m.write(DATA + i * 4, &(0x1000_0000u32 + i * 37).to_le_bytes())
                .unwrap();
        }
    };
    let mut trial = Trial::new(
        &mem_pairs,
        &st,
        "A64-MEM-1 LDP/STP + imm fold",
        &[],
        init_pairs,
    );
    assert!(trial.try_install_at(st.clone()));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    assert_eq!(
        trial
            .live
            .native
            .as_ref()
            .unwrap()
            .diagnostics
            .resident_cold_exits,
        0
    );

    // 2) 32-bit guest address wraparound near `0xffff_fff0` (and negative wrap near `0x0000_0004`):
    // Host `x27 + 0xffff_fff0 + 0x10 = x27 + 0x1_0000_0000` lands in the upper 128 KiB
    // inaccessible guard band, faults cleanly, and replays in Tier-0 at wrapped `0x0000_0000`!
    let wrap_load = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi + 0x10)).unwrap();
        a.mov(edx, dword_ptr(esi + 0x14)).unwrap();
        a.add(eax, edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
    });
    // Map page 0 (`0x0000_0000..0x4000`) and run with `esi = 0xffff_fff0` (iter 0 wraps
    // `esi+0x10 -> 0x0`, `esi+0x14 -> 0x4`; iter 1 has `esi = 0xffff_fff8`, wraps to `0x8`, `0xc`;
    // iter 2 has `esi = 0x0`, no wrap -> `0x10`, `0x14`!).
    let mut wrap_st = initial(4);
    wrap_st.regs[6] = 0xffff_fff0;
    let init_page0 = |m: &mut adv_cpu_core::Memory| {
        m.map(0, HOST_PAGE, READ | WRITE).unwrap();
        for i in 0..16u32 {
            m.write(i * 4, &(0x2200_0000u32 + i * 11).to_le_bytes())
                .unwrap();
        }
    };
    let mut trial = Trial::new_window(
        0,
        0x6_0000,
        &wrap_load,
        &wrap_st,
        "A64-MEM-1 32-bit wraparound near 0xffff_fff0",
        &[],
        init_page0,
    );
    assert!(trial.try_install_at(initial(4)));
    assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);

    // Negative displacement wraparound near `0x0000_0004`: `[esi - 0x10]` wraps to `0xffff_fff4`
    // (unmapped -> exact fault classification & state matching Tier-0!).
    let neg_wrap = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi - 0x10)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
    });
    let mut neg_st = initial(2);
    neg_st.regs[6] = 0x0000_0004;
    let mut trial = Trial::new_window(
        0,
        0x6_0000,
        &neg_wrap,
        &neg_st,
        "A64-MEM-1 negative wraparound fault near 0x0000_0004",
        &[],
        init_page0,
    );
    assert!(trial.try_install_at(st.clone()));
    let expected = trial.reference.run(trial.stop, 128).unwrap();
    let got = trial.live.run(trial.stop, 128).unwrap();
    assert_eq!(
        got, expected,
        "negative wraparound fault outcome must match Tier-0"
    );
    trial.same_state();

    // 3) STP split-page fault: first half hits RW page, second half hits RO page -> exact replay!
    let stp_split = Image::loop_body(|a, head, _| {
        a.mov(dword_ptr(edi), eax).unwrap();
        a.mov(dword_ptr(edi + 4), edx).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let mut split_st = initial(2);
    split_st.regs[0] = 0x1122_3344;
    split_st.regs[2] = 0x5566_7788;
    split_st.regs[7] = DATA + HOST_PAGE as u32 - 4; // [edi] in RW page, [edi+4] in RO page
    let mut trial = Trial::new(
        &stp_split,
        &split_st,
        "A64-MEM-1 STP split-page RO fault",
        &[],
        |m| {
            m.map(DATA + HOST_PAGE as u32, HOST_PAGE, READ).unwrap();
        },
    );
    assert!(trial.try_install_at(initial(2)));
    let expected = trial.reference.run(trial.stop, 128).unwrap();
    let got = trial.live.run(trial.stop, 128).unwrap();
    assert_eq!(got, expected, "STP split-page RO fault must match Tier-0");
    trial.same_state();

    // 4) Compact window safety (IOS-MEM-1): compiling under compact mode keeps identical semantics.
    crate::translate::opt::back::with_compact_window(true, || {
        let mut trial = Trial::new_window(
            0,
            0x6_0000,
            &wrap_load,
            &wrap_st,
            "IOS-MEM-1 compact window wraparound",
            &[],
            init_page0,
        );
        assert!(trial.try_install_at(initial(4)));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
    });
}

// spec: A64-OPT-4, A64-OPT-6, A64F-FP-7
#[test]
fn resident_x87_pc24_directed_rounding_overflow_does_not_saturate_to_f32_max() {
    let mul_loop = Image::loop_body(|a, head, _| {
        a.fld(dword_ptr(esi)).unwrap();
        a.fmul(dword_ptr(esi + 4)).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let two_127 = 2.0f32.powi(127);
    let two_128 = 2.0f64.powi(128);
    type Row = (f32, f32, f64);
    let mul_cases: &[(u16, &str, [Row; 3])] = &[
        (
            0x0c7f,
            "PC24+RZ",
            [
                (2.0, 3.0, 6.0),
                (two_127, 2.0, two_128),
                (-two_127, 2.0, -two_128),
            ],
        ),
        (
            0x047f,
            "PC24+RD",
            [
                (2.0, 3.0, 6.0),
                (-two_127, 2.0, -two_128),
                (two_127, 2.0, two_128),
            ],
        ),
        (
            0x087f,
            "PC24+RU",
            [
                (2.0, 3.0, 6.0),
                (two_127, 2.0, two_128),
                (-two_127, 2.0, -two_128),
            ],
        ),
    ];
    for &(control, label, rows) in mul_cases {
        let mut st = initial(rows.len() as u32);
        st.x87.control = control;
        st.x87.status = 0x20;
        let mut trial = Trial::new(
            &mul_loop,
            &st,
            format!("resident {label} mul overflow"),
            &[],
            |m| {
                for (i, &(x, y, _)) in rows.iter().enumerate() {
                    m.write(DATA + i as u32 * 8, &x.to_le_bytes()).unwrap();
                    m.write(DATA + i as u32 * 8 + 4, &y.to_le_bytes()).unwrap();
                }
            },
        );
        assert!(trial.try_install_at(st.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .diagnostics
                .resident_cold_exits
                > 0,
            "{label}: overflow must bail out of resident fast path"
        );
        for (i, &(_, _, expected)) in rows.iter().enumerate() {
            let bytes: [u8; 8] = trial
                .live
                .memory
                .read(OUTPUT + i as u32 * 8, 8)
                .unwrap()
                .try_into()
                .unwrap();
            let got = f64::from_le_bytes(bytes);
            assert_eq!(
                got.to_bits(),
                expected.to_bits(),
                "{label} row {i}: expected {expected:e}, got {got:e} (f32::MAX is {:e})",
                f64::from(f32::MAX)
            );
        }
    }

    let add_loop = Image::loop_body(|a, head, _| {
        a.fld(dword_ptr(esi)).unwrap();
        a.fadd(dword_ptr(esi + 4)).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
    });
    let ulp_max = 2.0f32.powi(104);
    let add_cases: &[(u16, &str, [Row; 4])] = &[
        (
            0x087f,
            "PC24+RU add",
            [
                (1.0, 2.0, 3.0),
                (f32::MAX, 1.0, two_128),
                (f32::MAX, ulp_max, two_128),
                (-f32::MAX, -ulp_max, -two_128),
            ],
        ),
        (
            0x047f,
            "PC24+RD add",
            [
                (1.0, 2.0, 3.0),
                (f32::MAX, 1.0, f64::from(f32::MAX)),
                (f32::MAX, ulp_max, two_128),
                (-f32::MAX, -1.0, -two_128),
            ],
        ),
        (
            0x0c7f,
            "PC24+RZ add",
            [
                (1.0, 2.0, 3.0),
                (f32::MAX, 1.0, f64::from(f32::MAX)),
                (f32::MAX, ulp_max, two_128),
                (-f32::MAX, -ulp_max, -two_128),
            ],
        ),
    ];
    for &(control, label, rows) in add_cases {
        let mut st = initial(rows.len() as u32);
        st.x87.control = control;
        st.x87.status = 0x20;
        let mut trial = Trial::new(
            &add_loop,
            &st,
            format!("resident {label} overflow"),
            &[],
            |m| {
                for (i, &(x, y, _)) in rows.iter().enumerate() {
                    m.write(DATA + i as u32 * 8, &x.to_le_bytes()).unwrap();
                    m.write(DATA + i as u32 * 8 + 4, &y.to_le_bytes()).unwrap();
                }
            },
        );
        assert!(trial.try_install_at(st.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .diagnostics
                .resident_cold_exits
                > 0,
            "{label}: overflow must bail out of resident fast path"
        );
        for (i, &(_, _, expected)) in rows.iter().enumerate() {
            let bytes: [u8; 8] = trial
                .live
                .memory
                .read(OUTPUT + i as u32 * 8, 8)
                .unwrap()
                .try_into()
                .unwrap();
            let got = f64::from_le_bytes(bytes);
            assert_eq!(
                got.to_bits(),
                expected.to_bits(),
                "{label} row {i}: expected {expected:e}, got {got:e}"
            );
        }
    }

    // Also verify PC53 directed rounding overflow (2^1023 * 2 = 2^1024 in x87 80-bit)
    // does not saturate to f64::MAX.
    let pc53_mul = Image::loop_body(|a, head, _| {
        a.fstp(st0).unwrap();
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul(qword_ptr(esi + 8)).unwrap();
        a.add(esi, 16).unwrap();
        latch(a, head);
    });
    let two_1023 = f64::from_bits(0x7fe0_0000_0000_0000);
    for &(control, x, y, label) in &[
        (0x0e7fu16, two_1023, 2.0f64, "PC53+RZ"),
        (0x067f, two_1023, 2.0, "PC53+RD"),
        (0x0a7f, -two_1023, 2.0, "PC53+RU"),
    ] {
        let mut st = initial(2);
        st.x87.control = control;
        st.x87.status = 0x20;
        st.x87.push(adv_cpu_core::floating::fast::extended(0.0));
        let mut trial = Trial::new(
            &pc53_mul,
            &st,
            format!("resident {label} mul overflow"),
            &[],
            |m| {
                m.write(DATA, &2.0f64.to_le_bytes()).unwrap();
                m.write(DATA + 8, &3.0f64.to_le_bytes()).unwrap();
                m.write(DATA + 16, &x.to_le_bytes()).unwrap();
                m.write(DATA + 24, &y.to_le_bytes()).unwrap();
            },
        );
        assert!(trial.try_install_at(st.clone()));
        assert_eq!(trial.compare(4096).0, RunOutcome::ReachedStop);
        assert!(
            trial
                .live
                .native
                .as_ref()
                .unwrap()
                .diagnostics
                .resident_cold_exits
                > 0,
            "{label}: overflow must bail out of resident fast path"
        );
        let top = ((trial.live.state.x87.status >> 11) & 7) as usize;
        let top_val = trial.live.state.x87.regs[top];
        let sign = if x.is_sign_negative() { 0x8000u16 } else { 0 };
        let expected_reg = adv_cpu_core::X87Register::from_parts(1 << 63, sign | (0x3fff + 1024));
        assert_eq!(
            top_val, expected_reg,
            "{label}: expected 80-bit ±2^1024 ({expected_reg:?}), got {top_val:?}"
        );
    }
}

// spec: A64F-FP-5, A64-OPT-6
#[test]
fn resident_sse_stores_keep_lazy_fpsr_armed_when_mxcsr_holds_every_pending_bit() {
    let body = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
        a.mulps(xmm0, xmm1).unwrap();
        a.addps(xmm0, xmm1).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    const N: u32 = 64;
    // `tiny` puts a subnormal input in iteration 40, which raises DE and UE
    // midway; otherwise every iteration raises only PE.
    for (mxcsr, tiny, max_folds) in [
        (0x1fa0u32, false, 1u64),
        (0x1f80, false, 2),
        (0x1fa0, true, N as u64),
        (0x1f80, true, N as u64),
    ] {
        let mut state = initial(N);
        state.mxcsr = mxcsr;
        let mut trial = Trial::new(
            &body,
            &state,
            format!("store loop mxcsr={mxcsr:#x} tiny={tiny}"),
            &[],
            |m| {
                for i in 0..N * 8 {
                    let x = if tiny && i == 40 * 8 {
                        f32::from_bits(0x0000_0400)
                    } else {
                        1.0f32 + i as f32 * 0.3
                    };
                    m.write(DATA + i * 4, &x.to_le_bytes()).unwrap();
                }
            },
        );
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(1 << 20).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        assert!(native.resident_arrivals(body.head).unwrap() > 0);
        if adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP) {
            let folds = native.diagnostics.fp.fpsr_folds;
            assert!(
                folds <= max_folds,
                "mxcsr={mxcsr:#x} tiny={tiny}: {folds} FPSR folds for {N} stores"
            );
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Flag {
    Denormal,
    Every,
}

// spec: A64F-FP-5, A64-OPT-6
#[test]
fn resident_sse_cold_exit_after_skipped_fpsr_commits_keeps_mxcsr_exact() {
    // Per iteration: SSE products stored as a vector pair and a GP pair, then
    // a byte rewritten in place at a per-iteration address. Iteration FAIL's
    // address is a watched code line, which leaves the resident form cold.
    let body = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
        a.mulps(xmm0, xmm1).unwrap();
        a.addps(xmm1, xmm0).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.movups(xmmword_ptr(edi + 16), xmm1).unwrap();
        a.movd(eax, xmm0).unwrap();
        a.movd(edx, xmm1).unwrap();
        a.mov(dword_ptr(edi + 32), eax).unwrap();
        a.mov(dword_ptr(edi + 36), edx).unwrap();
        a.mov(ebx, dword_ptr(esi + 32)).unwrap();
        a.mov(al, byte_ptr(ebx)).unwrap();
        a.mov(byte_ptr(ebx), al).unwrap();
        a.add(esi, 48).unwrap();
        a.add(edi, 48).unwrap();
        latch(a, head);
    });
    const N: u32 = 64;
    const FAIL: u32 = 40;
    const SCRATCH: u32 = DATA + 0x2000;
    const ONCE: u32 = 5;
    // Resident SSE forms assume PE (`front.rs`), so MXCSR.PE is already set.
    // With `Denormal`, iteration ONCE alone raises DE, which MXCSR lacks: a
    // cold exit that dropped the committed FPSR would lose it.
    for (mxcsr, flag) in [(0x1fa0u32, Flag::Denormal), (0x1fa0, Flag::Every)] {
        let mut state = initial(N);
        state.mxcsr = mxcsr;
        let mut trial = Trial::new(
            &body,
            &state,
            format!("cold exit mxcsr={mxcsr:#x} {flag:?}"),
            &[],
            |m| {
                for i in 0..N {
                    let base = DATA + i * 48;
                    for c in 0..8u32 {
                        let x = match flag {
                            Flag::Every => 1.0f32 + (i * 8 + c) as f32 * 0.3,
                            Flag::Denormal if i == ONCE && c == 0 => f32::from_bits(0x0000_0400),
                            _ => (c % 4 + 1) as f32,
                        };
                        m.write(base + c * 4, &x.to_le_bytes()).unwrap();
                    }
                    let target = if i == FAIL { CODE + 2 } else { SCRATCH + i };
                    m.write(base + 32, &target.to_le_bytes()).unwrap();
                }
                m.protect(CODE, HOST_PAGE, READ | WRITE | EXEC).unwrap();
            },
        );
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(1 << 20).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        let fp = native.diagnostics.fp;
        assert!(
            native.diagnostics.resident_cold_exits > 0,
            "mxcsr={mxcsr:#x} {flag:?}: iteration {FAIL} must leave cold, got {fp:?}"
        );
        if adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP) {
            assert!(
                fp.fpsr_folds <= 3,
                "mxcsr={mxcsr:#x} {flag:?}: stores before the cold exit must skip folds, got {fp:?}"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mixed {
    Normal,
    /// One iteration's SSE input is denormal while MXCSR.DE is clear.
    SseDenormal,
    /// One iteration's x87 input is an f64 denormal while x87 DE is set, so
    /// the load passes, the product is normal, and only FPSR.IDC tells it apart.
    X87Denormal,
}

// spec: A64F-FP-5, A64-OPT-6
#[test]
fn resident_mixed_sse_x87_loop_keeps_fpcr_and_fpsr_out_of_the_iteration() {
    let body = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
        a.mulps(xmm0, xmm1).unwrap();
        a.addps(xmm1, xmm0).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.movups(xmmword_ptr(edi + 16), xmm1).unwrap();
        a.fld(qword_ptr(esi + 32)).unwrap();
        a.fmul(qword_ptr(esi + 40)).unwrap();
        a.fstp(qword_ptr(edi + 40)).unwrap();
        // Leave +0 in the popped register: native forms do not keep the
        // stale value of an empty x87 register.
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.add(esi, 48).unwrap();
        a.add(edi, 48).unwrap();
        latch(a, head);
    });
    const N: u32 = 64;
    const ONCE: u32 = 9;
    for case in [Mixed::Normal, Mixed::SseDenormal, Mixed::X87Denormal] {
        let mut state = initial(N);
        state.mxcsr = 0x1fa0;
        state.x87.control = 0x027f;
        state.x87.status = if case == Mixed::X87Denormal {
            0x22
        } else {
            0x20
        };
        let mut trial = Trial::new(&body, &state, format!("mixed {case:?}"), &[], |m| {
            for i in 0..N {
                let base = DATA + i * 48;
                for c in 0..8u32 {
                    let x = if case == Mixed::SseDenormal && i == ONCE && c == 0 {
                        f32::from_bits(0x0000_0400)
                    } else {
                        1.0f32 + (i * 8 + c) as f32 * 0.3
                    };
                    m.write(base + c * 4, &x.to_le_bytes()).unwrap();
                }
                let y = if case == Mixed::X87Denormal && i == ONCE {
                    f64::from_bits(0x0008_0000_0000_0000)
                } else {
                    1.1 + f64::from(i)
                };
                // A normal, exact product of the denormal: no value check sees it.
                let z = if case == Mixed::X87Denormal && i == ONCE {
                    2f64.powi(60)
                } else {
                    1.3
                };
                m.write(base + 32, &y.to_le_bytes()).unwrap();
                m.write(base + 40, &z.to_le_bytes()).unwrap();
            }
        });
        assert!(trial.try_install_at(state.clone()));
        assert_eq!(trial.compare(1 << 20).0, RunOutcome::ReachedStop);
        let native = trial.live.native.as_ref().unwrap();
        let fp = native.diagnostics.fp;
        assert!(native.resident_arrivals(body.head).unwrap() > 0, "{case:?}");
        if adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP) {
            assert!(
                fp.fpcr_writes <= 6,
                "{case:?}: FPCR must not switch per iteration, got {fp:?}"
            );
            assert!(
                fp.fpsr_folds <= 4,
                "{case:?}: x87 must not fold FPSR per iteration, got {fp:?}"
            );
            // One commit before the SSE stores, the x87 segment's end check,
            // and the segment's entry check after the SSE arithmetic.
            assert!(
                fp.fpsr_reads <= u64::from(3 * N) + 4,
                "{case:?}: at most three FPSR reads per iteration, got {fp:?}"
            );
        }
        if case == Mixed::X87Denormal
            && adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP)
        {
            assert!(
                fp.fp_speculation_failures > 0,
                "{case:?}: x87 IDC must fail the segment, got {fp:?}"
            );
        }
    }
}

// spec: A64F-FP-5
#[test]
fn sse_loop_fp_state_counters_per_mxcsr_mode() {
    let sse = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.mulps(xmm0, xmmword_ptr(esi + 16)).unwrap();
        a.addps(xmm0, xmm7).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    let ldmxcsr = Image::loop_body(|a, head, _| {
        a.ldmxcsr(dword_ptr(esi + 28)).unwrap();
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.mulps(xmm0, xmm7).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    let mixed = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.mulps(xmm0, xmm7).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.fld(dword_ptr(esi + 16)).unwrap();
        a.fmul(dword_ptr(esi + 20)).unwrap();
        a.fstp(dword_ptr(edi + 8)).unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.add(esi, 32).unwrap();
        a.add(edi, 16).unwrap();
        latch(a, head);
    });
    const N: u32 = 64;
    const K: u64 = N as u64;
    // (name, loop, MXCSR, at most FPCR writes, FPSR reads, FPSR folds).
    // Under DAZ the SSE FPCR has FIZ, which x87 must not run under (it would
    // flush f64-denormal operands), so the mixed loop switches FPCR twice per
    // iteration; `ldmxcsr` alternating RN and RD changes the rounding mode
    // once per iteration. Every other loop keeps FP state out of the iteration.
    #[allow(clippy::type_complexity)]
    let cases: [(&str, &Image, u32, u64, u64, u64); 8] = [
        ("default", &sse, 0x1f80, 2, 1, 1),
        ("DAZ", &sse, 0x1fc0, 2, 1, 1),
        ("FTZ", &sse, 0x9f80, 2, 1, 1),
        ("RD", &sse, 0x3f80, 2, 1, 1),
        ("RZ", &sse, 0x7f80, 2, 1, 1),
        ("ldmxcsr", &ldmxcsr, 0x1f80, 2, 1, 1),
        ("ldmxcsr RN/RD", &ldmxcsr, 0x1f80, K + 2, 1, 1),
        ("mixed DAZ", &mixed, 0x1fc0, 2 * K + 2, K + 1, K + 1),
    ];
    for (name, body, mxcsr, writes, reads, folds) in cases {
        let mut state = initial(N);
        state.mxcsr = mxcsr;
        let mut trial = Trial::new(body, &state, name.to_string(), &[], |m| {
            for i in 0..N * 8 {
                let x = 1.0f32 + i as f32 * 0.37;
                m.write(DATA + i * 4, &x.to_le_bytes()).unwrap();
            }
            for i in 0..N {
                let value = if name == "ldmxcsr RN/RD" && i % 2 == 1 {
                    0x3f80
                } else {
                    mxcsr
                };
                m.write(DATA + i * 32 + 28, &value.to_le_bytes()).unwrap();
            }
        });
        assert_eq!(trial.compare(1 << 20).0, RunOutcome::ReachedStop);
        let fp = trial.live.native.as_ref().unwrap().diagnostics.fp;
        if adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP) {
            assert!(
                fp.fpcr_writes <= writes && fp.fpsr_reads <= reads && fp.fpsr_folds <= folds,
                "{name}: at most {writes} FPCR writes, {reads} FPSR reads and {folds} folds, got {fp:?}"
            );
        }
    }
}

// spec: A64F-FP-1, A64F-FP-5, A64-OPT-6
#[test]
fn resident_shared_x87_segments_match_the_interpreter_on_nans_and_invalid_conversions() {
    // x87 add, divide, compare and integer store between SSE arithmetic, so
    // every x87 op runs in a segment under the SSE FPCR (`AH = 1`).
    let body = Image::loop_body(|a, head, _| {
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.mulps(xmm0, xmm7).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.fld(qword_ptr(esi + 16)).unwrap();
        a.fadd(qword_ptr(esi + 24)).unwrap();
        a.fld(qword_ptr(esi + 32)).unwrap();
        a.fdivp(st1, st0).unwrap();
        a.fld1().unwrap();
        a.fcomip(st0, st1).unwrap();
        a.setb(byte_ptr(edi + 16)).unwrap();
        a.fistp(dword_ptr(edi + 20)).unwrap();
        // Leave +0 in both popped registers: native forms do not keep the
        // stale value of an empty x87 register.
        a.fldz().unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fstp(st0).unwrap();
        a.addps(xmm0, xmm7).unwrap();
        a.movups(xmmword_ptr(edi + 32), xmm0).unwrap();
        a.add(esi, 48).unwrap();
        a.add(edi, 48).unwrap();
        latch(a, head);
    });
    const N: u32 = 32;
    const ONCE: u32 = 7;
    const QNAN: u64 = 0x7ff8_0000_0000_0001;
    const SNAN: u64 = 0x7ff0_0000_0000_0002;
    // (name, a, b, divisor) for iteration ONCE; other iterations are finite.
    let cases: [(&str, u64, u64, u64); 7] = [
        ("QNaN operand", QNAN, 1.5f64.to_bits(), 2.0f64.to_bits()),
        ("SNaN operand", 1.5f64.to_bits(), SNAN, 2.0f64.to_bits()),
        ("QNaN + SNaN", QNAN, SNAN, 2.0f64.to_bits()),
        ("SNaN + QNaN", SNAN | 1 << 50, QNAN | 2, 2.0f64.to_bits()),
        ("0 / 0", 0, 0, 0),
        ("x / 0", 1.0f64.to_bits(), 0, 0),
        ("fistp overflow", 1.0e10f64.to_bits(), 0, 1.0f64.to_bits()),
    ];
    for (name, a, b, divisor) in cases {
        // Without and with IE already raised, which lets forms keep NaNs.
        for status in [0x20u16, 0x21] {
            let mut state = initial(N);
            state.mxcsr = 0x1fa0;
            state.x87.control = 0x027f;
            state.x87.status = status;
            state.xmm[7] = [0x3f, 0xc0, 0, 0]
                .repeat(4)
                .iter()
                .rev()
                .copied()
                .collect::<Vec<u8>>()
                .try_into()
                .unwrap();
            let mut trial = Trial::new(
                &body,
                &state,
                format!("{name} status={status:#x}"),
                &[],
                |m| {
                    for i in 0..N {
                        let base = DATA + i * 48;
                        for c in 0..4u32 {
                            let x = 1.0f32 + (i * 4 + c) as f32 * 0.3;
                            m.write(base + c * 4, &x.to_le_bytes()).unwrap();
                        }
                        let (x, y, z) = if i == ONCE {
                            (a, b, divisor)
                        } else {
                            (
                                (1.1 + f64::from(i)).to_bits(),
                                0.25f64.to_bits(),
                                3.0f64.to_bits(),
                            )
                        };
                        m.write(base + 16, &x.to_le_bytes()).unwrap();
                        m.write(base + 24, &y.to_le_bytes()).unwrap();
                        m.write(base + 32, &z.to_le_bytes()).unwrap();
                    }
                },
            );
            assert!(trial.try_install_at(state.clone()));
            assert_eq!(trial.compare(1 << 20).0, RunOutcome::ReachedStop, "{name}");
            let native = trial.live.native.as_ref().unwrap();
            // The installed form runs until iteration ONCE leaves it or the loop ends.
            assert!(
                native.resident_arrivals(body.head).unwrap() > 0
                    || native.diagnostics.resident_cold_exits > 0,
                "{name} status={status:#x}: the form never ran"
            );
        }
    }
}

// spec: A64-OPT-4, A64-OPT-5, A64-OPT-6, A64F-FP-5
#[test]
fn cortex_fpsr_mask_validation_lowers_and_matches_interpreter() {
    use crate::translate::opt::back::{CoreClass, with_core_class};

    // 3-product sum: 3 strict Muls + 1 Add sink -> 1 Op::FpValidate chunk (4, 3).
    // Selects FpsrMask on CortexBig (witness_cost = 12 > 8) and CortexLittle (16 > 14).
    let dot3 = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul(qword_ptr(esi + 8)).unwrap();
        a.fld(qword_ptr(esi + 16)).unwrap();
        a.fmul(qword_ptr(esi + 24)).unwrap();
        a.faddp(st1, st0).unwrap();
        a.fld(qword_ptr(esi + 32)).unwrap();
        a.fmul(qword_ptr(esi + 40)).unwrap();
        a.faddp(st1, st0).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 48).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
        // Zero popped empty x87 slots so Trial::same_state compares identical raw bytes.
        a.fldz().unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fstp(st0).unwrap();
    });

    // 5-product sum: 5 strict Muls + 1 Add sink -> 2 consecutive Op::FpValidate chunks.
    let dot5 = Image::loop_body(|a, head, _| {
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul(qword_ptr(esi + 8)).unwrap();
        for pair in 1..5u32 {
            a.fld(qword_ptr(esi + pair * 16)).unwrap();
            a.fmul(qword_ptr(esi + pair * 16 + 8)).unwrap();
            a.faddp(st1, st0).unwrap();
        }
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 80).unwrap();
        a.add(edi, 8).unwrap();
        latch(a, head);
        a.fldz().unwrap();
        a.fldz().unwrap();
        a.fstp(st0).unwrap();
        a.fstp(st0).unwrap();
    });

    for class in [CoreClass::CortexBig, CoreClass::CortexLittle] {
        with_core_class(class, || {
            let mut state = initial(4);
            state.x87.control = 0x027f;
            state.x87.status = 0x20;

            let mut trial = Trial::new(&dot3, &state, format!("{class:?} dot3 normal"), &[], |m| {
                let rows = [
                    [1.5f64, 2.0, -3.0, 0.5, 4.0, 0.25],
                    [0.0, 10.0, 2.0, -2.0, 1.0, 4.0],
                    [7.25, 1.25, -0.5, 6.0, 3.0, -2.0],
                    [-1.0, 1.0, 2.0, 0.5, 0.0, 9.0],
                ];
                for (r, row) in rows.iter().enumerate() {
                    for (c, v) in row.iter().enumerate() {
                        m.write(DATA + (r * 6 + c) as u32 * 8, &v.to_le_bytes())
                            .unwrap();
                    }
                }
            });
            assert!(trial.try_install_at(state.clone()));
            assert_eq!(trial.compare(8192).0, RunOutcome::ReachedStop);
            let native = trial.live.native.as_ref().unwrap();
            assert!(native.resident_arrivals(dot3.head).unwrap() > 0);
            assert_eq!(native.diagnostics.resident_cold_exits, 0);
            assert!(
                native.diagnostics.fp.fpsr_reads > 0,
                "{class:?} dot3 should execute FpsrMask validation"
            );

            // Overflow, underflow, and NaN must trigger cold recovery and match Tier-0.
            for (label, bad) in [
                ("overflow", [1e308f64, 1e308, 1.0, 1.0, 1.0, 1.0]),
                ("underflow", [1e-300f64, 1e-300, 1.0, 1.0, 1.0, 1.0]),
                ("nan", [f64::NAN, 1.0, 1.0, 1.0, 1.0, 1.0]),
            ] {
                let mut trial_bad =
                    Trial::new(&dot3, &state, format!("{class:?} dot3 {label}"), &[], |m| {
                        let rows = [
                            [1.5f64, 2.0, -3.0, 0.5, 4.0, 0.25],
                            bad,
                            [2.0, 3.0, 1.0, 4.0, 5.0, 0.5],
                            [3.0, 1.0, 2.0, 2.0, 1.0, 1.0],
                        ];
                        for (r, row) in rows.iter().enumerate() {
                            for (c, v) in row.iter().enumerate() {
                                m.write(DATA + (r * 6 + c) as u32 * 8, &v.to_le_bytes())
                                    .unwrap();
                            }
                        }
                    });
                assert!(trial_bad.try_install_at(state.clone()));
                assert_eq!(trial_bad.compare(8192).0, RunOutcome::ReachedStop);
                assert!(
                    trial_bad
                        .live
                        .native
                        .as_ref()
                        .unwrap()
                        .diagnostics
                        .resident_cold_exits
                        > 0,
                    "{class:?} dot3 {label} must bail on FPSR sticky bit"
                );
            }

            // Multi-chunk Op::FpValidate segment must clear FPSR at segment start and match Tier-0.
            let mut trial5 = Trial::new(
                &dot5,
                &state,
                format!("{class:?} dot5 multi-chunk"),
                &[],
                |m| {
                    for r in 0..4u32 {
                        for c in 0..10u32 {
                            let val = 1.0 + f64::from(r) * 0.5 + f64::from(c) * 0.25;
                            m.write(DATA + (r * 10 + c) * 8, &val.to_le_bytes())
                                .unwrap();
                        }
                    }
                },
            );
            assert!(trial5.try_install_at(state.clone()));
            assert_eq!(trial5.compare(8192).0, RunOutcome::ReachedStop);
            let native5 = trial5.live.native.as_ref().unwrap();
            assert!(native5.resident_arrivals(dot5.head).unwrap() > 0);
            assert_eq!(native5.diagnostics.resident_cold_exits, 0);
            assert!(native5.diagnostics.fp.fpsr_reads > 0);
        });
    }
}

/// Loops with frame cells and other accesses that move by constants.
type Framed = (&'static str, fn(&mut CodeAssembler, CodeLabel));
const FRAMED: [Framed; 8] = [
    ("counter in the frame", |a, head| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.inc(esi).unwrap();
        a.inc(edi).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
    ("sum in the frame", |a, head| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(dword_ptr(esp + 12), eax).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
    ("pointers in the frame", |a, head| {
        a.mov(eax, dword_ptr(esp + 16)).unwrap();
        a.mov(edx, dword_ptr(eax)).unwrap();
        a.add(eax, 4).unwrap();
        a.mov(dword_ptr(esp + 16), eax).unwrap();
        a.mov(eax, dword_ptr(esp + 20)).unwrap();
        a.not(edx).unwrap();
        a.mov(dword_ptr(eax), edx).unwrap();
        a.add(eax, 4).unwrap();
        a.mov(dword_ptr(esp + 20), eax).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
    ("an index that runs down", |a, head| {
        a.mov(ecx, dword_ptr(esp + 8)).unwrap();
        a.mov(eax, dword_ptr(esi + ecx * 4 - 4)).unwrap();
        a.add(dword_ptr(esp + 12), eax).unwrap();
        a.mov(dword_ptr(edi + ecx * 4 - 4), eax).unwrap();
        a.dec(ecx).unwrap();
        a.mov(dword_ptr(esp + 8), ecx).unwrap();
        a.jne(head).unwrap();
    }),
    ("bytes of a cell", |a, head| {
        a.mov(al, byte_ptr(esi)).unwrap();
        a.add(byte_ptr(esp + 13), al).unwrap();
        a.mov(eax, dword_ptr(esp + 12)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.inc(esi).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
    ("rows of four", |a, head| {
        let mut column = a.create_label();
        a.mov(ecx, 4).unwrap();
        a.set_label(&mut column).unwrap();
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(dword_ptr(esp + 12), eax).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.inc(esi).unwrap();
        a.inc(edi).unwrap();
        a.dec(ecx).unwrap();
        a.jne(column).unwrap();
        a.add(edi, 3).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
    ("a fixed address read each time", |a, head| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(dword_ptr(esp + 12), eax).unwrap();
        a.xor(dword_ptr(esp + 16), eax).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
    ("two ways to store", |a, head| {
        let mut other = a.create_label();
        let mut next = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.test(eax, 1).unwrap();
        a.jz(other).unwrap();
        a.inc(dword_ptr(esp + 12)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.jmp(next).unwrap();
        a.set_label(&mut other).unwrap();
        a.add(dword_ptr(esp + 16), eax).unwrap();
        a.set_label(&mut next).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    }),
];

fn framed_memory(m: &mut Memory, count: u32, [from, to]: [u32; 2]) {
    m.write(DATA, &vector_data(0x4f)).unwrap();
    for (offset, value) in [(8, count), (12, 0x0102_0304), (16, from), (20, to)] {
        m.write(FRAME + offset, &value.to_le_bytes()).unwrap();
    }
}

// spec: A64-OPT-3
#[test]
fn deferred_frame_writes_are_exact_at_every_stop() {
    for (name, body) in FRAMED {
        let image = Image::loop_body(|a, head, _| body(a, head));
        let count = 200;
        let cpu = initial(count);
        let mut trial = Trial::new(&image, &cpu, name, &[], |m| {
            framed_memory(m, count, [DATA, OUTPUT]);
        });
        assert!(trial.try_install_at(cpu), "{name}");
        let native = trial.live.native.as_ref().unwrap();
        assert!(native.slice_guards(image.head)[0], "{name}");
        for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333] {
            trial.compare(fuel);
            trial.same_state();
        }
        assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
        trial.same_state();
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn deferred_frame_writes_reach_memory_at_a_fault() {
    for (name, body) in FRAMED {
        let image = Image::loop_body(|a, head, _| body(a, head));
        for before in [1, 6, 40, 41] {
            let count = 200;
            let mut cpu = initial(count);
            let boundary = SPECIAL + HOST_PAGE as u32;
            let to = boundary - 4 * before;
            cpu.regs[7] = to;
            if name == "an index that runs down" {
                continue;
            }
            let extra = [(SPECIAL, HOST_PAGE)];
            let context = format!("{name}, {before} before");
            let mut trial = Trial::new(&image, &cpu, context, &extra, |m| {
                m.map(SPECIAL, 2 * HOST_PAGE, READ | WRITE).unwrap();
                m.protect(boundary, HOST_PAGE, READ).unwrap();
                framed_memory(m, count, [DATA, to]);
            });
            assert!(trial.try_install_at(cpu), "{}", trial.context);
            let outcome = trial.live.run(trial.stop, 30_000).unwrap();
            assert_eq!(outcome, trial.reference.run(trial.stop, 30_000).unwrap());
            assert!(
                matches!(outcome, RunOutcome::WriteFault { .. }),
                "{}",
                trial.context
            );
            trial.same_state();
        }
    }
}

// spec: A64-OPT-3
#[test]
fn accesses_that_meet_the_frame_keep_its_writes_in_order() {
    // Either pointer starts in the frame or runs into it.
    for (name, body) in FRAMED {
        let image = Image::loop_body(|a, head, _| body(a, head));
        for distance in [-900i32, -256, -64, -8, 0, 8, 12, 16, 24, 64] {
            for written in [false, true] {
                let count = 24;
                let mut cpu = initial(count);
                let near = FRAME.wrapping_add_signed(distance);
                let at = if written {
                    [DATA, near]
                } else {
                    [near, OUTPUT]
                };
                [cpu.regs[6], cpu.regs[7]] = at;
                let context = format!("{name}, {distance} from the frame, written {written}");
                let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                    framed_memory(m, count, at);
                });
                if !trial.try_install_at(cpu) {
                    continue;
                }
                for fuel in [9, 50, 3_000] {
                    trial.compare(fuel);
                    trial.same_state();
                }
            }
        }
    }
}

// spec: A64-OPT-3, A64-CTL-7
#[test]
fn an_array_in_the_frame_reaches_a_cell_after_a_slice() {
    // One slice cannot bring EDI down to the cell at ESP + 12. The next can.
    const TOP: u32 = 0x5ff0;
    let image = Image::loop_body(|a, head, _| {
        let mut fill = a.create_label();
        a.lea(edi, dword_ptr(esp + TOP)).unwrap();
        a.mov(ecx, ebx).unwrap();
        a.set_label(&mut fill).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.dec(edi).unwrap();
        a.dec(ecx).unwrap();
        a.jne(fill).unwrap();
        a.add(dword_ptr(esp + 12), 5).unwrap();
        a.dec(edx).unwrap();
        a.jne(head).unwrap();
    });
    let mut cpu = initial(1);
    cpu.regs[0] = 0x5a;
    cpu.regs[2] = 2;
    cpu.regs[3] = TOP - 9;
    let extra = [(STACK + HOST_PAGE as u32, HOST_PAGE)];
    let mut trial = Trial::new(&image, &cpu, "array in the frame", &extra, |m| {
        m.map(STACK + HOST_PAGE as u32, HOST_PAGE, READ | WRITE)
            .unwrap();
        framed_memory(m, 1, [DATA, OUTPUT]);
    });
    assert!(trial.try_install_at(cpu));
    assert_eq!(trial.compare(400_000).0, RunOutcome::ReachedStop);
    trial.same_state();
}

/// Loops that read an object through ESI, and some another through EBX, each
/// time around although they store through EDI.
const REREAD: [Framed; 6] = [
    ("a bound read after the store", |a, head| {
        a.mov(dword_ptr(edi + ecx * 4), eax).unwrap();
        a.add(eax, 3).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esi + 8)).unwrap();
        a.jl(head).unwrap();
    }),
    ("a term read before the store", |a, head| {
        a.mov(edx, dword_ptr(esi + 4)).unwrap();
        a.add(edx, ecx).unwrap();
        a.mov(dword_ptr(edi + ecx * 4), edx).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esi + 8)).unwrap();
        a.jl(head).unwrap();
    }),
    ("two objects", |a, head| {
        a.mov(edx, dword_ptr(esi + 4)).unwrap();
        a.xor(edx, dword_ptr(ebx + 12)).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
        a.add(edi, 4).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esi + 8)).unwrap();
        a.jl(head).unwrap();
    }),
    ("a store to another field", |a, head| {
        a.add(eax, dword_ptr(esi + 4)).unwrap();
        a.mov(dword_ptr(esi + 12), eax).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.inc(edi).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esi + 8)).unwrap();
        a.jl(head).unwrap();
    }),
    ("a store on one path", |a, head| {
        let mut skip = a.create_label();
        a.test(ecx, 1).unwrap();
        a.jz(skip).unwrap();
        a.mov(dword_ptr(edi + ecx * 4), eax).unwrap();
        a.set_label(&mut skip).unwrap();
        a.add(eax, dword_ptr(esi + 4)).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esi + 8)).unwrap();
        a.jl(head).unwrap();
    }),
    ("stores that run down", |a, head| {
        a.mov(dl, byte_ptr(esi + 4)).unwrap();
        a.mov(byte_ptr(edi), dl).unwrap();
        a.dec(edi).unwrap();
        a.inc(ecx).unwrap();
        a.cmp(ecx, dword_ptr(esi + 8)).unwrap();
        a.jl(head).unwrap();
    }),
];

/// The registers of a loop in `REREAD`, whose object is at `object`.
fn reread(object: u32, to: u32) -> CpuState {
    let mut cpu = initial(0);
    cpu.regs[0] = 0x0102_0304;
    cpu.regs[1] = 0;
    cpu.regs[3] = DATA + 0x40;
    cpu.regs[6] = object;
    cpu.regs[7] = to;
    cpu
}

fn reread_memory(m: &mut Memory, object: u32, count: u32) {
    m.write(DATA, &vector_data(0x35)).unwrap();
    for (offset, value) in [(4, 0x1020_3041), (8, count), (12, 7)] {
        m.write(object + offset, &u32::to_le_bytes(value)).unwrap();
    }
}

// spec: A64-OPT-5
#[test]
fn loads_that_stores_miss_leave_the_loop() {
    for (name, body) in REREAD {
        let image = Image::loop_body(|a, head, _| body(a, head));
        // The object lies past what one slice can store.
        let (object, to) = (STACK + 0x40, DATA + 0x1000);
        let cpu = reread(object, to);
        let mut trial = Trial::new(&image, &cpu, name, &[], |m| {
            reread_memory(m, object, 300);
        });
        assert!(trial.try_install_at(cpu), "{name}");
        let native = trial.live.native.as_ref().unwrap();
        assert!(native.slice_guards(image.head)[1], "{name}");
        for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333] {
            trial.compare(fuel);
            trial.same_state();
        }
        assert_eq!(trial.compare(30_000).0, RunOutcome::ReachedStop);
        trial.same_state();
    }
}

// spec: A64-OPT-5
#[test]
fn loads_that_a_store_reaches_see_what_it_writes() {
    for (name, body) in REREAD {
        let image = Image::loop_body(|a, head, _| body(a, head));
        let object = DATA + 0x800;
        for distance in [-400i32, -64, -9, -4, 0, 4, 5, 8, 11, 12, 16, 100] {
            let cpu = reread(object, object.wrapping_add_signed(distance));
            let context = format!("{name}, stores from {distance}");
            let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                reread_memory(m, object, 120);
            });
            if !trial.try_install_at(cpu) {
                continue;
            }
            for fuel in [9, 50, 700] {
                trial.compare(fuel);
                trial.same_state();
            }
        }
    }
}

// spec: A64-OPT-5, A64-OPT-6
#[test]
fn a_load_that_left_the_loop_keeps_faults_in_order() {
    // The store faults on a protected page, or the object is not there.
    for (name, body) in REREAD {
        let image = Image::loop_body(|a, head, _| body(a, head));
        for missing in [false, true] {
            let present = STACK + 0x40;
            let object = if missing { SPECIAL + 0x40 } else { present };
            let to = OUTPUT + HOST_PAGE as u32 - 0x1000 - 32;
            let cpu = reread(object, to);
            let context = format!("{name}, object missing: {missing}");
            let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                reread_memory(m, present, 300);
            });
            if !trial.try_install_at(cpu) {
                continue;
            }
            let outcome = trial.live.run(trial.stop, 30_000).unwrap();
            assert_eq!(
                outcome,
                trial.reference.run(trial.stop, 30_000).unwrap(),
                "{}",
                trial.context
            );
            trial.same_state();
        }
    }
}

// spec: A64-OPT-3, A64-CTL-7
#[test]
fn a_guarded_form_checks_again_before_its_next_slice() {
    let single: Framed = ("one loop", |a, head| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(dword_ptr(esp + 12), eax).unwrap();
        a.xor(dword_ptr(esp + 12), 0x5a5a_1235u32).unwrap();
        a.mov(eax, dword_ptr(esp + 12)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.inc(esi).unwrap();
        a.inc(edi).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    });
    let nested: Framed = ("rows", |a, head| {
        let mut column = a.create_label();
        a.mov(esi, dword_ptr(esp + 16)).unwrap();
        a.mov(edi, dword_ptr(esp + 20)).unwrap();
        a.mov(ecx, 40).unwrap();
        a.set_label(&mut column).unwrap();
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.add(dword_ptr(esp + 12), eax).unwrap();
        a.xor(dword_ptr(esp + 12), 0x5a5a_1235u32).unwrap();
        a.mov(eax, dword_ptr(esp + 12)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.inc(esi).unwrap();
        a.inc(edi).unwrap();
        a.dec(ecx).unwrap();
        a.jne(column).unwrap();
        a.inc(dword_ptr(esp + 16)).unwrap();
        a.dec(dword_ptr(esp + 8)).unwrap();
        a.jne(head).unwrap();
    });
    for ((name, body), count) in [(single, 0x3f00), (nested, 700)] {
        let image = Image::loop_body(|a, head, _| body(a, head));
        let mut cpu = initial(count);
        cpu.regs[7] = SPECIAL;
        let extra = [(SPECIAL, HOST_PAGE)];
        let mut trial = Trial::new(&image, &cpu, name, &extra, |m| {
            m.map(SPECIAL, HOST_PAGE, READ | WRITE).unwrap();
            framed_memory(m, count, [DATA, SPECIAL]);
        });
        trial.live.native.as_mut().unwrap().count_resident_entries = true;
        assert!(trial.try_install_at(cpu), "{name}");
        let native = trial.live.native.as_ref().unwrap();
        assert!(native.slice_guards(image.head)[0], "{name}");
        // Whole slices, and fuel that ends within one.
        for fuel in [70_000, 1_000, 40_000] {
            trial.compare(fuel);
            trial.same_state();
        }
        assert_eq!(trial.compare(400_000).0, RunOutcome::ReachedStop);
        trial.same_state();
    }
}

/// One instruction each that a loop runs on what it loads.
type Single = (&'static str, fn(&mut CodeAssembler));
const SINGLES: [Single; 64] = [
    ("ror m32, imm", |a| a.ror(dword_ptr(ebx + 4), 3).unwrap()),
    ("rol m32, cl", |a| a.rol(dword_ptr(ebx + 4), cl).unwrap()),
    ("shl m32, imm", |a| a.shl(dword_ptr(ebx + 4), 1).unwrap()),
    ("sar m32, cl", |a| a.sar(dword_ptr(ebx + 4), cl).unwrap()),
    ("shr m16, imm", |a| a.shr(word_ptr(ebx + 4), 3).unwrap()),
    ("sar m8, cl", |a| a.sar(byte_ptr(ebx + 5), cl).unwrap()),
    ("shl m8, imm", |a| a.shl(byte_ptr(ebx + 5), 7).unwrap()),
    ("shr r8, cl", |a| a.shr(ah, cl).unwrap()),
    ("shl r16, cl", |a| a.shl(ax, cl).unwrap()),
    ("sar r16, cl", |a| a.sar(dx, cl).unwrap()),
    ("xchg r32", |a| a.xchg(eax, edx).unwrap()),
    ("xchg r16", |a| a.xchg(ax, dx).unwrap()),
    ("xchg r8", |a| a.xchg(al, ah).unwrap()),
    ("cbw", |a| a.cbw().unwrap()),
    ("cwd", |a| a.cwd().unwrap()),
    ("neg r8", |a| a.neg(ah).unwrap()),
    ("neg r16", |a| a.neg(dx).unwrap()),
    ("neg m32", |a| a.neg(dword_ptr(ebx + 4)).unwrap()),
    ("neg m8", |a| a.neg(byte_ptr(ebx + 6)).unwrap()),
    ("not r8", |a| a.not(al).unwrap()),
    ("not m16", |a| a.not(word_ptr(ebx + 4)).unwrap()),
    ("shrd", |a| a.shrd(eax, edx, 16).unwrap()),
    ("shld m32", |a| a.shld(dword_ptr(ebx + 4), eax, 5).unwrap()),
    ("mul r8", |a| a.mul(dl).unwrap()),
    ("imul m8", |a| a.imul(byte_ptr(ebx + 6)).unwrap()),
    ("mul r16", |a| a.mul(dx).unwrap()),
    ("imul m16", |a| a.imul(word_ptr(ebx + 6)).unwrap()),
    ("imul r16, r16", |a| a.imul_2(ax, dx).unwrap()),
    ("imul r16, m16, imm", |a| {
        a.imul_3(dx, word_ptr(ebx + 4), -77).unwrap()
    }),
    ("rcl r32, 1", |a| a.rcl(eax, 1).unwrap()),
    ("rcr r32, 1", |a| a.rcr(eax, 1).unwrap()),
    ("rcl r32, imm", |a| a.rcl(edx, 5).unwrap()),
    ("rcr r32, imm", |a| a.rcr(edx, 31).unwrap()),
    ("rcr m32, 1", |a| a.rcr(dword_ptr(ebx + 4), 1).unwrap()),
    ("rol r8, 1", |a| a.rol(al, 1).unwrap()),
    ("ror r8, cl", |a| a.ror(ah, cl).unwrap()),
    ("rol m16, cl", |a| a.rol(word_ptr(ebx + 4), cl).unwrap()),
    ("ror r16, 8", |a| a.ror(dx, 8).unwrap()),
    ("bsf r32", |a| a.bsf(edx, eax).unwrap()),
    ("bsr m32", |a| a.bsr(edx, dword_ptr(ebx + 4)).unwrap()),
    ("bsf r16", |a| a.bsf(dx, ax).unwrap()),
    ("bsr r16", |a| a.bsr(ax, dx).unwrap()),
    ("bsf of zero", |a| {
        a.and(eax, 0x40).unwrap();
        a.bsf(edx, eax).unwrap();
    }),
    ("bt r32, r32", |a| a.bt(eax, edx).unwrap()),
    ("bts r32, r32", |a| a.bts(eax, edx).unwrap()),
    ("btr r16, imm", |a| a.btr(ax, 9).unwrap()),
    ("btc m32, imm", |a| a.btc(dword_ptr(ebx + 4), 17).unwrap()),
    ("xadd r32", |a| a.xadd(eax, edx).unwrap()),
    ("xadd m32", |a| a.xadd(dword_ptr(ebx + 4), edx).unwrap()),
    ("xadd r8", |a| a.xadd(ah, al).unwrap()),
    ("xadd itself", |a| a.xadd(edx, edx).unwrap()),
    ("cmpxchg r32", |a| a.cmpxchg(edx, ebx).unwrap()),
    ("cmpxchg m32", |a| {
        a.cmpxchg(dword_ptr(ebx + 4), edx).unwrap()
    }),
    ("cmpxchg equal", |a| {
        a.mov(eax, dword_ptr(ebx + 4)).unwrap();
        a.cmpxchg(dword_ptr(ebx + 4), edx).unwrap();
    }),
    ("cmpxchg m8", |a| a.cmpxchg(byte_ptr(ebx + 4), dl).unwrap()),
    ("cmpxchg eax", |a| a.cmpxchg(eax, edx).unwrap()),
    ("clc", |a| a.clc().unwrap()),
    ("stc", |a| a.stc().unwrap()),
    ("cmc", |a| a.cmc().unwrap()),
    ("lea r16", |a| {
        a.lea(dx, dword_ptr(eax + edx * 2 + 5)).unwrap()
    }),
    ("div r8", |a| {
        a.and(eax, 0x7ff).unwrap();
        a.or(edx, 0x81).unwrap();
        a.div(dl).unwrap();
    }),
    ("idiv r8", |a| {
        a.movsx(eax, al).unwrap();
        a.or(edx, 0x41).unwrap();
        a.and(edx, 0x7f).unwrap();
        a.idiv(dl).unwrap();
    }),
    ("div m16", |a| {
        a.mov(edx, 3).unwrap();
        a.or(word_ptr(ebx + 4), 0x4001).unwrap();
        a.div(word_ptr(ebx + 4)).unwrap();
    }),
    ("idiv r16", |a| {
        a.mov(ebp, 0x1235).unwrap();
        a.cwd().unwrap();
        a.idiv(bp).unwrap();
    }),
];

// spec: A64-OPT-9
#[test]
fn loops_run_rarer_integer_instructions() {
    for (name, single) in SINGLES {
        // Whether something reads the flags before others replace them.
        for read in [false, true] {
            let image = Image::loop_body(|a, head, _| {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.lea(edx, dword_ptr(eax + eax * 2 + 0x1357)).unwrap();
                a.add(eax, dword_ptr(ebx + 4)).unwrap();
                single(a);
                if read {
                    a.setc(byte_ptr(edi + 9)).unwrap();
                    a.sets(byte_ptr(edi + 10)).unwrap();
                    a.setp(byte_ptr(edi + 11)).unwrap();
                    a.seto(byte_ptr(edi + 12)).unwrap();
                }
                a.mov(dword_ptr(edi), eax).unwrap();
                a.mov(dword_ptr(edi + 4), edx).unwrap();
                a.add(esi, 4).unwrap();
                a.dec(ecx).unwrap();
                a.jne(head).unwrap();
            });
            let mut cpu = initial(90);
            cpu.regs[3] = DATA + 0x800;
            let context = format!("{name}, flags read: {read}");
            let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                m.write(DATA, &vector_data(0x91)).unwrap();
            });
            assert!(trial.try_install_at(cpu), "{}", trial.context);
            for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
                trial.compare(fuel);
                trial.same_state();
            }
        }
    }
}

// spec: A64-OPT-1, A64-OPT-9
#[test]
fn a_path_around_an_instruction_keeps_the_loop() {
    // `daa` runs in Tier-1 code only.
    let around = |every: bool| {
        Image::loop_body(move |a, head, _| {
            let mut skip = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.test(eax, 0x1f).unwrap();
            if !every {
                a.jne(skip).unwrap();
            }
            a.daa().unwrap();
            a.set_label(&mut skip).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.add(esi, 4).unwrap();
            a.add(edi, 4).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        })
    };
    for every in [false, true] {
        let image = around(every);
        let cpu = initial(200);
        let mut trial = Trial::new(&image, &cpu, format!("every: {every}"), &[], |m| {
            m.write(DATA, &vector_data(0x6b)).unwrap();
        });
        assert_eq!(trial.try_install_at(cpu), !every, "{}", trial.context);
        for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
            trial.compare(fuel);
            trial.same_state();
        }
    }
}

/// How the loop below gets to one of its two paths.
#[derive(Clone, Copy, Debug)]
enum Through {
    Memory,
    Register,
    Switch,
}

// spec: A64-OPT-8, A64-OPT-9
#[test]
fn loops_check_where_an_indirect_transfer_goes() {
    const OBJECTS: u32 = DATA + 0x1000;
    const TABLE: u32 = DATA + 0x1800;
    const MARKS: [u32; 2] = [0x1357_9bdf, 0x2468_ace0];
    for through in [Through::Memory, Through::Register, Through::Switch] {
        let image = Image::loop_body(|a, head, stop| {
            let mut join = a.create_label();
            let returns = !matches!(through, Through::Switch);
            a.mov(ebx, dword_ptr(esi)).unwrap();
            a.mov(eax, dword_ptr(ebx)).unwrap();
            match through {
                Through::Memory => a.call(dword_ptr(eax * 4 + TABLE)).unwrap(),
                Through::Register => {
                    a.lea(eax, dword_ptr(eax * 4 + TABLE)).unwrap();
                    a.mov(eax, dword_ptr(eax)).unwrap();
                    a.cmp(ecx, 7).unwrap();
                    a.call(eax).unwrap();
                }
                Through::Switch => a.jmp(dword_ptr(eax * 4 + TABLE)).unwrap(),
            }
            a.set_label(&mut join).unwrap();
            a.setb(byte_ptr(edi + 4)).unwrap();
            a.mov(dword_ptr(edi), edx).unwrap();
            a.add(esi, 4).unwrap();
            a.add(edi, 8).unwrap();
            latch(a, head);
            a.jmp(stop).unwrap();
            for (i, mark) in MARKS.into_iter().enumerate() {
                a.mov(edx, mark).unwrap();
                if i == 0 {
                    a.add(edx, dword_ptr(ebx + 4)).unwrap();
                } else {
                    a.xor(edx, dword_ptr(ebx + 4)).unwrap();
                }
                if returns {
                    a.ret().unwrap();
                } else {
                    a.jmp(join).unwrap();
                }
            }
        });
        let paths = MARKS.map(|mark| {
            let bytes = mark.to_le_bytes();
            let at = image.code.windows(4).position(|w| w == bytes).unwrap();
            CODE + at as u32 - 1
        });
        type Order = (&'static str, fn(u32) -> u32);
        let orders: [Order; 3] = [
            ("one way", |_| 0),
            ("a change", |i| u32::from(i >= 40)),
            ("by turns", |i| u32::from(i % 3 == 1)),
        ];
        for (order, path) in orders {
            let mut cpu = initial(90);
            cpu.regs[6] = DATA;
            cpu.regs[7] = DATA + 0x2000;
            let context = format!("{through:?}, {order}");
            let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
                for i in 0..90 {
                    let object = OBJECTS + path(i) * 8;
                    m.write(DATA + i * 4, &object.to_le_bytes()).unwrap();
                }
                for i in 0..2 {
                    m.write(OBJECTS + i * 8, &i.to_le_bytes()).unwrap();
                    m.write(OBJECTS + i * 8 + 4, &(0x7000_0001 + i).to_le_bytes())
                        .unwrap();
                    m.write(TABLE + i * 4, &paths[i as usize].to_le_bytes())
                        .unwrap();
                }
            });
            assert!(trial.try_install_at(cpu), "{}", trial.context);
            for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
                trial.compare(fuel);
                trial.same_state();
            }
            // A loop that keeps changing its way is given up in the end.
            let native = trial.live.native.as_ref().unwrap();
            let arrivals = native.resident_arrivals(image.head);
            assert!(order != "one way" || arrivals.unwrap() > 0);
        }
    }
}

// spec: A64-OPT-1, A64-OPT-9
#[test]
fn loops_check_returns_they_cannot_prove() {
    // The callee moves the stack where its layout cannot be followed, and
    // sometimes returns past an instruction.
    let image = Image::loop_body(|a, head, stop| {
        let mut callee = a.create_label();
        let mut plain = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.call(callee).unwrap();
        a.inc(edx).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        latch(a, head);
        a.jmp(stop).unwrap();
        a.set_label(&mut callee).unwrap();
        a.mov(ebx, esp).unwrap();
        a.sub(esp, dword_ptr(ebp)).unwrap();
        a.push(eax).unwrap();
        a.imul_3(eax, dword_ptr(esp), 5).unwrap();
        a.mov(esp, ebx).unwrap();
        a.test(eax, 0x1f).unwrap();
        a.jne(plain).unwrap();
        a.inc(dword_ptr(esp)).unwrap();
        a.set_label(&mut plain).unwrap();
        a.ret().unwrap();
    });
    for (often, step) in [(false, 0x20), (true, 1)] {
        let mut cpu = initial(90);
        cpu.regs[5] = DATA + 0x800;
        let context = format!("returns elsewhere: {often}");
        let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
            for i in 0..90u32 {
                m.write(DATA + i * 4, &(i * step + 1).to_le_bytes())
                    .unwrap();
            }
            m.write(DATA + 0x800, &0x20u32.to_le_bytes()).unwrap();
        });
        assert!(trial.try_install_at(cpu), "{}", trial.context);
        for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
            trial.compare(fuel);
            trial.same_state();
        }
    }
}

// spec: A64-OPT-1, A64-OPT-9
#[test]
fn a_loop_may_have_the_return_of_its_function_on_its_way() {
    let image = Image::loop_body(|a, head, _| {
        let mut next = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.lea(eax, dword_ptr(eax + eax * 4 + 3)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.dec(ecx).unwrap();
        a.jne(next).unwrap();
        a.ret().unwrap();
        a.set_label(&mut next).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.jmp(head).unwrap();
    });
    let cpu = initial(200);
    let mut trial = Trial::new(&image, &cpu, "a return on the way", &[], |m| {
        m.write(DATA, &vector_data(0x4d)).unwrap();
        m.write(FRAME, &image.stop.to_le_bytes()).unwrap();
    });
    assert!(trial.try_install_at(cpu));
    for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
        trial.compare(fuel);
        trial.same_state();
    }
}

// spec: A64-OPT-9
#[test]
fn loops_run_locked_operations_on_ordinary_memory() {
    let image = Image::loop_body(|a, head, _| {
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(edx, 1).unwrap();
        a.xchg(dword_ptr(ebx), edx).unwrap();
        a.lock().add(dword_ptr(ebx + 4), eax).unwrap();
        a.lock().inc(dword_ptr(ebx + 8)).unwrap();
        a.lock().xadd(dword_ptr(ebx + 12), eax).unwrap();
        a.mov(edx, eax).unwrap();
        a.mov(eax, dword_ptr(ebx + 16)).unwrap();
        a.lock().cmpxchg(dword_ptr(ebx + 16), edx).unwrap();
        a.setne(byte_ptr(ebx + 20)).unwrap();
        a.lock().bts(dword_ptr(ebx + 24), 5).unwrap();
        a.mov(dword_ptr(ebx), 0).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
    });
    // Across words, the ordinary path runs them.
    for (at, aligned) in [(0x800, true), (0x802, false)] {
        let mut cpu = initial(90);
        cpu.regs[3] = DATA + at;
        let context = format!("aligned: {aligned}");
        let mut trial = Trial::new(&image, &cpu, context, &[], |m| {
            m.write(DATA, &vector_data(0x35)).unwrap();
        });
        assert!(trial.try_install_at(cpu), "{}", trial.context);
        for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
            trial.compare(fuel);
            trial.same_state();
        }
    }
}

// spec: A64-OPT-1, A64-OPT-9
#[test]
fn a_loop_may_go_around_by_several_branches() {
    // The way that never branches returns, twice, before any way back.
    let image = Image::loop_body(|a, head, _| {
        let mut more = a.create_label();
        let mut odd = a.create_label();
        let mut last = a.create_label();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.dec(ecx).unwrap();
        a.jne(more).unwrap();
        a.ret().unwrap();
        a.set_label(&mut more).unwrap();
        a.test(al, 1).unwrap();
        a.jne(odd).unwrap();
        a.cmp(eax, 0x1234_5678).unwrap();
        a.jne(last).unwrap();
        a.ret().unwrap();
        a.set_label(&mut odd).unwrap();
        a.imul_3(eax, eax, 7).unwrap();
        a.set_label(&mut last).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.jmp(head).unwrap();
    });
    let cpu = initial(200);
    let mut trial = Trial::new(&image, &cpu, "several branches", &[], |m| {
        m.write(DATA, &vector_data(0x4d)).unwrap();
        m.write(FRAME, &image.stop.to_le_bytes()).unwrap();
    });
    assert!(trial.try_install_at(cpu));
    for fuel in [1, 2, 3, 5, 7, 11, 13, 40, 101, 333, 3_000] {
        trial.compare(fuel);
        trial.same_state();
    }
}
