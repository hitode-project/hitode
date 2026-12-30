//! Bounded native steps for the separate AMD64 scalar state.
use adv_cpu_core::{
    amd64::{ScalarState, ScalarStepError, apply_popf, check_target},
    virtual_memory::host_page_size,
};

use crate::{
    asm::Asm,
    cache::CodeCache,
    encode::{self, Cond, Reg, Shift, Size},
    translate::front::amd64::{
        AddressBase, AluSource, Condition, ConditionFlag, ConvertOp, DecodedStep, ExtendOp, FlagOp,
        GuestAddress, MemoryOp, PackedLogic, QwordTransfer, RegisterArithmetic, RegisterLogic,
        RegisterOperand, ShiftCount, ShiftOp, StringKind, StringRepeat, StringStep, UnaryOp,
        WideKind, decode_step,
    },
};

const RSP: usize = 4;

/// An explicit native step for a small AMD64 instruction slice. It does not
/// participate in the existing interpreter or i386 dispatch paths.
pub struct RegisterJit {
    cache: CodeCache,
    add_entries: [Option<usize>; 4],
    add32_entry: Option<usize>,
    copy_entries: [Option<usize>; 2],
    zero_extend8_entry: Option<usize>,
    sub_entry: Option<usize>,
    sub32_entry: Option<usize>,
    logic_entries: [Option<usize>; RegisterLogic::LEAF_COUNT],
    condition_entries: [Option<usize>; 5],
    select_entry: Option<usize>,
    move_single_entry: Option<usize>,
    packed_and_not_entry: Option<usize>,
    carry_entries: [Option<usize>; 4],
    unary_entries: [Option<usize>; 4],
    shift_entries: [Option<usize>; 8],
    extend_entries: [Option<usize>; 9],
    multiply_entries: [Option<usize>; 2],
    swap_entries: [Option<usize>; 2],
    convert_entries: [Option<usize>; 4],
}

/// A generated register/control step, or a guest transfer for the runtime to finish.
pub enum StepOutcome {
    Declined,
    Native,
    CheckedRead(PendingRead),
    CheckedWrite(PendingWrite),
    CheckedModify(PendingModify),
}

/// A checked memory read whose ALU result is committed only after the matching store.
pub struct PendingModify {
    address: u64,
    width: usize,
    memory_dest: bool,
    reg: usize,
    source: u64,
    arithmetic: Option<RegisterArithmetic>,
    logic: Option<RegisterLogic>,
    unary: Option<UnaryOp>,
    shift: Option<(ShiftOp, u64)>,
    bit: Option<(Option<bool>, bool, u64)>,
    exchange: Option<usize>,
    next_rip: u64,
    flags: u64,
}

impl PendingModify {
    pub fn address(&self) -> u64 {
        self.address
    }

    pub fn width(&self) -> usize {
        self.width
    }
}

struct QwordResume {
    rip: u64,
    rsp: Option<u64>,
    rflags: Option<u64>,
    reg: Option<(usize, u64, usize)>,
    rbp: Option<u64>,
    rsi: Option<u64>,
    rdi: Option<u64>,
    rcx: Option<u64>,
    rdx: Option<u64>,
    keep_rip: bool,
}

impl QwordResume {
    fn plain(rip: u64) -> Self {
        Self {
            rip,
            rsp: None,
            rflags: None,
            reg: None,
            rbp: None,
            rsi: None,
            rdi: None,
            rcx: None,
            rdx: None,
            keep_rip: false,
        }
    }

    fn commit(self, state: &mut ScalarState) {
        if let Some(rsp) = self.rsp {
            state.regs[RSP] = rsp;
        }
        if let Some(rbp) = self.rbp {
            state.regs[5] = rbp;
        }
        if let Some(rsi) = self.rsi {
            state.regs[6] = rsi;
        }
        if let Some(rdi) = self.rdi {
            state.regs[7] = rdi;
        }
        if let Some(rcx) = self.rcx {
            state.regs[1] = rcx;
        }
        if let Some(rdx) = self.rdx {
            state.regs[2] = rdx;
        }
        if let Some((dst, value, width)) = self.reg {
            state.regs[dst] = merge_width(state.regs[dst], value, width);
        }
        if let Some(rflags) = self.rflags {
            state.rflags = rflags;
        }
        if !self.keep_rip {
            state.rip = self.rip;
        }
    }
}

enum QwordReadResume {
    Register {
        dst: usize,
        resume: QwordResume,
    },
    Extend {
        dst: usize,
        op: ExtendOp,
        dword: bool,
        resume: QwordResume,
    },
    Cmov {
        dst: usize,
        taken: bool,
        dword: bool,
        resume: QwordResume,
    },
    Return {
        next_sp: u64,
    },
    BitScan {
        dst: usize,
        reverse: bool,
        width: usize,
        resume: QwordResume,
    },
    Multiply {
        dst: usize,
        width: usize,
        resume: QwordResume,
    },
    Jump,
    Leave {
        next_rip: u64,
    },
    Call {
        next_rip: u64,
        next_sp: u64,
    },
    PushMemory {
        next_sp: u64,
        next_rip: u64,
    },
    PopMemory {
        address: u64,
        next_sp: u64,
        next_rip: u64,
    },
    Wide {
        kind: WideKind,
        width: usize,
        next_rip: u64,
    },
    ImulImmediate {
        dst: usize,
        immediate: u64,
        width: usize,
        resume: QwordResume,
    },
    StringSource {
        step: StringStep,
        dest: u64,
        delta: u64,
    },
    CmpsSource {
        step: StringStep,
        dest: u64,
        delta: u64,
    },
    StringCompare {
        step: StringStep,
        left: u64,
        delta: u64,
    },
    Scas {
        step: StringStep,
        delta: u64,
    },
    Lods {
        step: StringStep,
        delta: u64,
    },
    PopFlags {
        next_rip: u64,
        next_sp: u64,
    },
    Xadd {
        reg: usize,
        address: u64,
        width: usize,
        next_rip: u64,
    },
    Cmpxchg {
        reg: usize,
        address: u64,
        width: usize,
        next_rip: u64,
    },
    Cmpxchg8b {
        address: u64,
        next_rip: u64,
    },
}

/// A completed checked read, or the next access that must finish before state changes.
pub enum ReadFollow {
    Done,
    Read(PendingRead),
    Write(PendingWrite),
}

/// A native effective address, without any guest state or memory access committed.
pub struct PendingRead {
    address: u64,
    width: usize,
    resume: QwordReadResume,
}

impl PendingRead {
    pub fn address(&self) -> u64 {
        self.address
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Commit only after a checked guest read and, for a return, a canonical target.
    pub fn commit(self, state: &mut ScalarState, value: u64) -> Result<(), ScalarStepError> {
        match self.finish(state, value)? {
            ReadFollow::Done => Ok(()),
            ReadFollow::Read(_) | ReadFollow::Write(_) => {
                panic!("checked read needs a follow-up access")
            }
        }
    }

    /// Finish one checked read. A follow-up access leaves guest state unchanged.
    pub fn finish(
        self,
        state: &mut ScalarState,
        value: u64,
    ) -> Result<ReadFollow, ScalarStepError> {
        match self.resume {
            QwordReadResume::Register { dst, resume } => {
                state.regs[dst] = match self.width {
                    1 => (state.regs[dst] & !0xff) | (value & 0xff),
                    2 => (state.regs[dst] & !0xffff) | (value & 0xffff),
                    4 => u64::from(value as u32),
                    _ => value,
                };
                resume.commit(state);
            }
            QwordReadResume::Extend {
                dst,
                op,
                dword,
                resume,
            } => {
                let extended = match op {
                    ExtendOp::Zero8 => value & 0xff,
                    ExtendOp::Zero16 => value & 0xffff,
                    ExtendOp::Sign8 => i64::from(value as u8 as i8) as u64,
                    ExtendOp::Sign16 => i64::from(value as u16 as i16) as u64,
                    ExtendOp::Sign32 => i64::from(value as u32 as i32) as u64,
                };
                state.regs[dst] = if dword {
                    u64::from(extended as u32)
                } else {
                    extended
                };
                resume.commit(state);
            }
            QwordReadResume::Cmov {
                dst,
                taken,
                dword,
                resume,
            } => {
                let chosen = if taken { value } else { state.regs[dst] };
                state.regs[dst] = if dword {
                    u64::from(chosen as u32)
                } else {
                    chosen
                };
                resume.commit(state);
            }
            QwordReadResume::BitScan {
                dst,
                reverse,
                width,
                resume,
            } => {
                let src = mask_width(value, width);
                if src == 0 {
                    state.rflags |= 1 << 6;
                } else {
                    let index = if reverse {
                        63 - src.leading_zeros()
                    } else {
                        src.trailing_zeros()
                    };
                    state.regs[dst] = merge_width(state.regs[dst], u64::from(index), width);
                    state.rflags &= !(1 << 6);
                }
                resume.commit(state);
            }
            QwordReadResume::Multiply { dst, width, resume } => {
                let left = mask_width(state.regs[dst], width);
                let right = mask_width(value, width);
                let product = match width {
                    8 => left.wrapping_mul(right),
                    4 => u64::from((left as u32).wrapping_mul(right as u32)),
                    _ => u64::from((left as u16).wrapping_mul(right as u16)),
                };
                state.rflags = multiply_flags_width(width, state.rflags, left, right);
                state.regs[dst] = merge_width(state.regs[dst], product, width);
                resume.commit(state);
            }
            QwordReadResume::Jump => {
                // spec: A64A-AMD64-18
                check_target(value)?;
                state.rip = value;
            }
            QwordReadResume::Leave { next_rip } => {
                let frame = state.regs[5];
                state.regs[RSP] = frame.wrapping_add(8);
                state.regs[5] = value;
                state.rip = next_rip;
            }
            QwordReadResume::Return { next_sp } => {
                // spec: A64A-AMD64-30
                check_target(value)?;
                let mut resume = QwordResume::plain(value);
                resume.rsp = Some(next_sp);
                resume.commit(state);
            }
            QwordReadResume::Call { next_rip, next_sp } => {
                // spec: A64A-AMD64-30
                check_target(value)?;
                let mut resume = QwordResume::plain(value);
                resume.rsp = Some(next_sp);
                return Ok(ReadFollow::Write(PendingWrite {
                    address: next_sp,
                    value: next_rip,
                    width: 8,
                    resume,
                }));
            }
            QwordReadResume::PushMemory { next_sp, next_rip } => {
                let mut resume = QwordResume::plain(next_rip);
                resume.rsp = Some(next_sp);
                return Ok(ReadFollow::Write(PendingWrite {
                    address: next_sp,
                    value,
                    width: 8,
                    resume,
                }));
            }
            QwordReadResume::PopMemory {
                address,
                next_sp,
                next_rip,
            } => {
                let mut resume = QwordResume::plain(next_rip);
                resume.rsp = Some(next_sp);
                return Ok(ReadFollow::Write(PendingWrite {
                    address,
                    value,
                    width: 8,
                    resume,
                }));
            }
            QwordReadResume::Wide {
                kind,
                width,
                next_rip,
            } => {
                apply_wide(state, kind, width, value)?;
                state.rip = next_rip;
            }
            QwordReadResume::ImulImmediate {
                dst,
                immediate,
                width,
                resume,
            } => {
                let left = mask_width(value, width);
                let right = mask_width(immediate, width);
                let product = match width {
                    8 => left.wrapping_mul(right),
                    4 => u64::from((left as u32).wrapping_mul(right as u32)),
                    _ => u64::from((left as u16).wrapping_mul(right as u16)),
                };
                state.rflags = multiply_flags_width(width, state.rflags, left, right);
                state.regs[dst] = merge_width(state.regs[dst], product, width);
                resume.commit(state);
            }
            QwordReadResume::StringSource { step, dest, delta } => {
                return Ok(ReadFollow::Write(PendingWrite {
                    address: dest,
                    value: mask_width(value, usize::from(step.width)),
                    width: usize::from(step.width),
                    resume: string_resume(state, step, delta, None),
                }));
            }
            QwordReadResume::CmpsSource { step, dest, delta } => {
                return Ok(ReadFollow::Read(PendingRead {
                    address: dest,
                    width: usize::from(step.width),
                    resume: QwordReadResume::StringCompare {
                        step,
                        left: value,
                        delta,
                    },
                }));
            }
            QwordReadResume::StringCompare { step, left, delta } => {
                let flags = compare_flags(usize::from(step.width), state.rflags, left, value);
                string_resume(state, step, delta, Some(flags)).commit(state);
            }
            QwordReadResume::Xadd {
                reg,
                address,
                width,
                next_rip,
            } => {
                let loaded = mask_width(value, width);
                let source = mask_width(state.regs[reg], width);
                let sum = mask_width(loaded.wrapping_add(source), width);
                let flags = add_flags(width, state.rflags, loaded, source, sum);
                let mut resume = QwordResume::plain(next_rip);
                resume.rflags = Some(flags);
                resume.reg = Some((reg, loaded, width));
                return Ok(ReadFollow::Write(PendingWrite {
                    address,
                    value: sum,
                    width,
                    resume,
                }));
            }
            QwordReadResume::Cmpxchg {
                reg,
                address,
                width,
                next_rip,
            } => {
                let loaded = mask_width(value, width);
                let acc = mask_width(state.regs[0], width);
                let flags = compare_flags(width, state.rflags, acc, loaded);
                let matched = loaded == acc;
                let mut resume = QwordResume::plain(next_rip);
                resume.rflags = Some(flags);
                if !matched {
                    resume.reg = Some((0, loaded, width));
                }
                return Ok(ReadFollow::Write(PendingWrite {
                    address,
                    value: if matched {
                        mask_width(state.regs[reg], width)
                    } else {
                        loaded
                    },
                    width,
                    resume,
                }));
            }
            QwordReadResume::Cmpxchg8b { address, next_rip } => {
                let expected =
                    ((state.regs[2] & 0xffff_ffff) << 32) | (state.regs[0] & 0xffff_ffff);
                let matched = value == expected;
                let mut resume = QwordResume::plain(next_rip);
                resume.rflags = Some(if matched {
                    state.rflags | (1 << 6)
                } else {
                    state.rflags & !(1 << 6)
                });
                if !matched {
                    resume.reg = Some((0, value & 0xffff_ffff, 4));
                    resume.rdx = Some(value >> 32);
                }
                return Ok(ReadFollow::Write(PendingWrite {
                    address,
                    value: if matched {
                        ((state.regs[1] & 0xffff_ffff) << 32) | (state.regs[3] & 0xffff_ffff)
                    } else {
                        value
                    },
                    width: 8,
                    resume,
                }));
            }
            QwordReadResume::Scas { step, delta } => {
                let flags =
                    compare_flags(usize::from(step.width), state.rflags, state.regs[0], value);
                let mut resume = string_resume(state, step, delta, Some(flags));
                resume.rsi = None;
                resume.commit(state);
            }
            QwordReadResume::Lods { step, delta } => {
                let width = usize::from(step.width);
                state.regs[0] = match width {
                    1 => (state.regs[0] & !0xff) | (value & 0xff),
                    2 => (state.regs[0] & !0xffff) | (value & 0xffff),
                    4 => value & 0xffff_ffff,
                    _ => value,
                };
                let mut resume = string_resume(state, step, delta, None);
                resume.rdi = None;
                resume.commit(state);
            }
            QwordReadResume::PopFlags { next_rip, next_sp } => {
                state.rflags = apply_popf(state.rflags, value, 8);
                state.regs[RSP] = next_sp;
                state.rip = next_rip;
            }
        }
        Ok(ReadFollow::Done)
    }
}

/// A native effective address and captured source, without guest memory or state changes.
pub struct PendingWrite {
    address: u64,
    value: u64,
    width: usize,
    resume: QwordResume,
}

impl PendingWrite {
    pub fn address(&self) -> u64 {
        self.address
    }

    pub fn value(&self) -> u64 {
        self.value
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Commit register updates only after the runtime completed the guest write.
    pub fn commit(self, state: &mut ScalarState) {
        self.resume.commit(state);
    }
}

impl RegisterJit {
    pub fn new() -> Result<Self, String> {
        let page = host_page_size()?;
        Ok(Self {
            cache: CodeCache::with_limit(page, page, page)?,
            add_entries: [None; 4],
            add32_entry: None,
            copy_entries: [None; 2],
            zero_extend8_entry: None,
            sub_entry: None,
            sub32_entry: None,
            logic_entries: [None; RegisterLogic::LEAF_COUNT],
            condition_entries: [None; 5],
            select_entry: None,
            move_single_entry: None,
            packed_and_not_entry: None,
            carry_entries: [None; 4],
            unary_entries: [None; 4],
            shift_entries: [None; 8],
            extend_entries: [None; 9],
            multiply_entries: [None; 2],
            swap_entries: [None; 2],
            convert_entries: [None; 4],
        })
    }

    /// Try the first instruction in `bytes` without fetching guest memory.
    /// Returns `false` for memory operands and other unsupported forms, leaving state unchanged.
    pub fn step(&mut self, state: &mut ScalarState, bytes: &[u8]) -> Result<bool, String> {
        Ok(matches!(
            self.step_inner(state, bytes, false)?,
            StepOutcome::Native
        ))
    }

    /// Step from already-checked executable bytes. A pending transfer retires
    /// only when the runtime completes its usual checked guest memory access.
    pub fn step_or_prepare_memory(
        &mut self,
        state: &mut ScalarState,
        bytes: &[u8],
    ) -> Result<StepOutcome, String> {
        self.step_inner(state, bytes, true)
    }

    fn step_inner(
        &mut self,
        state: &mut ScalarState,
        bytes: &[u8],
        allow_memory: bool,
    ) -> Result<StepOutcome, String> {
        let op = match decode_step(state.rip, bytes) {
            Some(DecodedStep::Register(op)) => op,
            Some(DecodedStep::MoveSingle {
                dst,
                source,
                next_rip,
            }) => {
                // spec: A64A-AMD64-16
                let entry = self.move_single_entry()?;
                let old = u64::from_le_bytes(state.xmm[dst][..8].try_into().unwrap());
                let source = u64::from_le_bytes(state.xmm[source][..8].try_into().unwrap());
                let low = self.call_leaf(entry, old, source);
                state.xmm[dst][..8].copy_from_slice(&low.to_le_bytes());
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::PackedBitwise {
                operation,
                dst,
                source,
                next_rip,
            }) => {
                // spec: A64A-AMD64-22
                let entry = match operation {
                    PackedLogic::Xor => self.logic_entry(RegisterLogic::Xor),
                    PackedLogic::And => self.logic_entry(RegisterLogic::And),
                    PackedLogic::Or => self.logic_entry(RegisterLogic::Or),
                    PackedLogic::AndNot => self.packed_and_not_entry(),
                }?;
                let mut result = state.xmm[dst];
                let source = state.xmm[source];
                let (result_chunks, _) = result.as_chunks_mut::<8>();
                let (source_chunks, _) = source.as_chunks::<8>();
                for (lane, input) in result_chunks.iter_mut().zip(source_chunks.iter()) {
                    let lhs = u64::from_le_bytes(*lane);
                    let rhs = u64::from_le_bytes(*input);
                    *lane = self.call_leaf(entry, lhs, rhs).to_le_bytes();
                }
                state.xmm[dst] = result;
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::Memory(step)) if allow_memory => {
                // spec: A64A-AMD64-15
                return self.prepare_memory(state, step);
            }
            Some(DecodedStep::Wide {
                kind,
                width,
                source,
                next_rip,
            }) => {
                // spec: A64A-AMD64-34
                apply_wide(state, kind, usize::from(width), state.regs[source])
                    .map_err(|error| format!("{error:?}"))?;
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::String(step)) if allow_memory => {
                // spec: A64A-AMD64-15
                return self.prepare_string(state, step);
            }
            Some(DecodedStep::Xadd {
                dst,
                src,
                width,
                next_rip,
            }) => {
                // spec: A64A-AMD64-34
                apply_xadd(state, dst, src, usize::from(width));
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::Cmpxchg {
                dst,
                src,
                width,
                next_rip,
            }) => {
                // spec: A64A-AMD64-34
                apply_cmpxchg(state, dst, src, usize::from(width));
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::StackQword { transfer, next_rip }) if allow_memory => {
                // spec: A64A-AMD64-28
                let entry = self.add_entry(0)?;
                let sp = state.regs[RSP];
                let (address, next_sp) = match &transfer {
                    QwordTransfer::Read(_) => (sp, self.call_leaf(entry, sp, 8)),
                    QwordTransfer::Write(_) => {
                        let next_sp = self.call_leaf(entry, sp, (-8i64) as u64);
                        (next_sp, next_sp)
                    }
                };
                return Ok(pending_qword(
                    state,
                    transfer,
                    address,
                    next_rip,
                    Some(next_sp),
                ));
            }
            Some(DecodedStep::CallRelative {
                displacement,
                next_rip,
            }) if allow_memory => {
                // spec: A64A-AMD64-30
                let entry = self.add_entry(0)?;
                let target = self.call_leaf(entry, next_rip, displacement as u64);
                check_target(target).map_err(|error| format!("{error:?}"))?;
                let sp = self.call_leaf(entry, state.regs[RSP], (-8i64) as u64);
                return Ok(StepOutcome::CheckedWrite(PendingWrite {
                    address: sp,
                    value: next_rip,
                    width: 8,
                    resume: QwordResume {
                        rip: target,
                        rsp: Some(sp),
                        rflags: None,
                        reg: None,
                        rbp: None,
                        rsi: None,
                        rdi: None,
                        rcx: None,
                        keep_rip: false,
                        rdx: None,
                    },
                }));
            }
            Some(DecodedStep::Return { extra }) if allow_memory => {
                // spec: A64A-AMD64-30
                let entry = self.add_entry(0)?;
                let sp = state.regs[RSP];
                let next_sp = self.call_leaf(entry, sp, 8u64.wrapping_add(extra));
                return Ok(StepOutcome::CheckedRead(PendingRead {
                    address: sp,
                    width: 8,
                    resume: QwordReadResume::Return { next_sp },
                }));
            }
            Some(DecodedStep::CallRegister { target, next_rip }) if allow_memory => {
                // spec: A64A-AMD64-30
                let dest = state.regs[target];
                check_target(dest).map_err(|error| format!("{error:?}"))?;
                let entry = self.add_entry(0)?;
                let sp = self.call_leaf(entry, state.regs[RSP], (-8i64) as u64);
                return Ok(StepOutcome::CheckedWrite(PendingWrite {
                    address: sp,
                    value: next_rip,
                    width: 8,
                    resume: QwordResume {
                        rip: dest,
                        rsp: Some(sp),
                        rflags: None,
                        reg: None,
                        rbp: None,
                        rsi: None,
                        rdi: None,
                        rcx: None,
                        keep_rip: false,
                        rdx: None,
                    },
                }));
            }
            Some(DecodedStep::JumpRegister { target }) => {
                // spec: A64A-AMD64-18
                let dest = state.regs[target];
                check_target(dest).map_err(|error| format!("{error:?}"))?;
                state.rip = dest;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::Leave { next_rip }) if allow_memory => {
                return Ok(StepOutcome::CheckedRead(PendingRead {
                    address: state.regs[5],
                    width: 8,
                    resume: QwordReadResume::Leave { next_rip },
                }));
            }
            Some(DecodedStep::PushImmediate { value, next_rip }) if allow_memory => {
                let entry = self.add_entry(0)?;
                let sp = self.call_leaf(entry, state.regs[RSP], (-8i64) as u64);
                return Ok(StepOutcome::CheckedWrite(PendingWrite {
                    address: sp,
                    value,
                    width: 8,
                    resume: QwordResume {
                        rip: next_rip,
                        rsp: Some(sp),
                        rflags: None,
                        reg: None,
                        rbp: None,
                        rsi: None,
                        rdi: None,
                        rcx: None,
                        keep_rip: false,
                        rdx: None,
                    },
                }));
            }
            Some(DecodedStep::Flags { op, next_rip }) => {
                state.rflags = match op {
                    FlagOp::ClearCarry => state.rflags & !1,
                    FlagOp::SetCarry => state.rflags | 1,
                    FlagOp::ComplementCarry => state.rflags ^ 1,
                    FlagOp::ClearDirection => state.rflags & !(1 << 10),
                    FlagOp::SetDirection => state.rflags | (1 << 10),
                };
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::JumpRelative {
                displacement,
                next_rip,
            }) => {
                // spec: A64A-AMD64-18
                let entry = self.add_entry(0)?;
                let target = self.call_leaf(entry, next_rip, displacement as u64);
                check_target(target).map_err(|error| format!("{error:?}"))?;
                state.rip = target;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::JumpCondition {
                condition,
                target,
                next_rip,
            }) => {
                // spec: A64A-AMD64-13
                let taken = self.condition_holds(condition, state.rflags)?;
                let next = if taken {
                    check_target(target).map_err(|error| format!("{error:?}"))?;
                    target
                } else {
                    next_rip
                };
                state.rip = next;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::Nop { next_rip }) => {
                state.rip = next_rip;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::Cpuid | DecodedStep::Rdtsc) => {
                // spec: A64A-AMD64-31
                state
                    .step_scalar(bytes)
                    .map_err(|error| format!("{error:?}"))?;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::Scalar) => {
                // spec: A64A-AMD64-33
                state
                    .step_scalar(bytes)
                    .map_err(|error| format!("{error:?}"))?;
                return Ok(StepOutcome::Native);
            }
            Some(DecodedStep::PushFlags { next_rip }) if allow_memory => {
                // spec: A64A-AMD64-28
                let entry = self.add_entry(0)?;
                let sp = self.call_leaf(entry, state.regs[RSP], (-8i64) as u64);
                return Ok(StepOutcome::CheckedWrite(PendingWrite {
                    address: sp,
                    value: state.rflags | 2,
                    width: 8,
                    resume: QwordResume {
                        rip: next_rip,
                        rsp: Some(sp),
                        rflags: None,
                        reg: None,
                        rbp: None,
                        rsi: None,
                        rdi: None,
                        rcx: None,
                        keep_rip: false,
                        rdx: None,
                    },
                }));
            }
            Some(DecodedStep::PopFlags { next_rip }) if allow_memory => {
                // spec: A64A-AMD64-28
                let entry = self.add_entry(0)?;
                let sp = state.regs[RSP];
                let next_sp = self.call_leaf(entry, sp, 8);
                return Ok(StepOutcome::CheckedRead(PendingRead {
                    address: sp,
                    width: 8,
                    resume: QwordReadResume::PopFlags { next_rip, next_sp },
                }));
            }
            Some(
                DecodedStep::Memory(_)
                | DecodedStep::StackQword { .. }
                | DecodedStep::CallRelative { .. }
                | DecodedStep::CallRegister { .. }
                | DecodedStep::Leave { .. }
                | DecodedStep::PushImmediate { .. }
                | DecodedStep::Return { .. }
                | DecodedStep::String(_)
                | DecodedStep::PushFlags { .. }
                | DecodedStep::PopFlags { .. },
            )
            | None => return Ok(StepOutcome::Declined),
        };
        let value = match op.operand {
            RegisterOperand::Lea { address, wide } => {
                // spec: A64A-AMD64-7
                let value = self.effective_address(state, &address, false, None)?;
                Some(if wide { value } else { u64::from(value as u32) })
            }
            RegisterOperand::Immediate(value) | RegisterOperand::Immediate32(value) => {
                Some(self.immediate(value)?)
            }
            RegisterOperand::NarrowCopy { source } => Some(state.regs[source]),
            RegisterOperand::Copy32(source) => Some(self.copy(Size::W, state.regs[source])?),
            RegisterOperand::Copy64(source) => Some(self.copy(Size::X, state.regs[source])?),
            RegisterOperand::ZeroExtend8(source) => Some(self.zero_extend8(state.regs[source])?),
            RegisterOperand::SetCondition { condition } => {
                // spec: A64A-AMD64-12
                let bit = u64::from(self.condition_holds(condition, state.rflags)?);
                Some((state.regs[op.dst] & !0xff) | bit)
            }
            RegisterOperand::MoveCondition {
                source,
                condition,
                dword,
            } => {
                // spec: A64A-AMD64-14
                let bit = u64::from(self.condition_holds(condition, state.rflags)?);
                let old = if dword {
                    u64::from(state.regs[op.dst] as u32)
                } else {
                    state.regs[op.dst]
                };
                let chosen = self.select(old, state.regs[source], bit)?;
                Some(if dword {
                    u64::from(chosen as u32)
                } else {
                    chosen
                })
            }
            RegisterOperand::Logic(operation, source) => {
                // spec: A64A-AMD64-17 A64A-AMD64-23 A64A-AMD64-26
                let width = usize::from(op.width);
                let rhs = mask_width(alu_value(state, source), width);
                let address = self.logic_entry(operation)?;
                let result = mask_width(self.call_leaf(address, state.regs[op.dst], rhs), width);
                state.rflags = if width < 4 {
                    narrow_logic_flags(width, state.rflags, result)
                } else {
                    logic_flags(operation, state.rflags, result)
                };
                (!matches!(operation, RegisterLogic::Test | RegisterLogic::Test32))
                    .then_some(result)
            }
            RegisterOperand::Arithmetic(operation, source) => {
                let width = usize::from(op.width);
                let lhs = mask_width(state.regs[op.dst], width);
                let rhs = mask_width(alu_value(state, source), width);
                let result = if operation.carry_in() {
                    let entry = self.carry_entry(operation)?;
                    self.call_leaf3(entry, lhs, rhs, state.rflags & 1)
                } else {
                    let address = match operation {
                        RegisterArithmetic::Add => self.add_entry(0)?,
                        RegisterArithmetic::Add32 => self.add32_entry()?,
                        RegisterArithmetic::Sub | RegisterArithmetic::Cmp => self.sub_entry()?,
                        _ => self.sub32_entry()?,
                    };
                    self.call_leaf(address, lhs, rhs)
                };
                let result = mask_width(result, width);
                state.rflags = if width < 4 {
                    narrow_arithmetic_flags(operation, width, state.rflags, lhs, rhs, result)
                } else {
                    arithmetic_flags(operation, state.rflags, lhs, rhs, result)
                };
                operation.writes_destination().then_some(result)
            }
            RegisterOperand::Extend { op, source, dword } => {
                Some(self.extend(op, state.regs[source], dword)?)
            }
            RegisterOperand::Unary(unary, dword) => {
                let width = usize::from(op.width);
                let lhs = mask_width(state.regs[op.dst], width);
                let result = mask_width(self.unary(unary, lhs, dword || width < 4)?, width);
                state.rflags = if width < 4 {
                    narrow_unary_flags(unary, width, state.rflags, lhs, result)
                } else {
                    unary_flags(unary, dword, state.rflags, lhs, result)
                };
                Some(result)
            }
            RegisterOperand::BitTest {
                set,
                toggle,
                source,
            } => {
                let width = usize::from(op.width);
                let bits = (width * 8) as u64;
                let bit = alu_value(state, source) % bits;
                let value = mask_width(state.regs[op.dst], width);
                state.rflags = (state.rflags & !1) | ((value >> bit) & 1);
                if toggle {
                    Some(value ^ (1 << bit))
                } else {
                    set.map(|set| {
                        if set {
                            value | (1 << bit)
                        } else {
                            value & !(1 << bit)
                        }
                    })
                }
            }
            RegisterOperand::BitScan { source, reverse } => {
                let width = usize::from(op.width);
                let src = mask_width(state.regs[source], width);
                if src == 0 {
                    state.rflags |= 1 << 6;
                    None
                } else {
                    let index = if reverse {
                        63 - src.leading_zeros()
                    } else {
                        src.trailing_zeros()
                    };
                    state.rflags &= !(1 << 6);
                    Some(u64::from(index))
                }
            }
            RegisterOperand::Shift {
                op: shift,
                count,
                dword: _,
            } if op.width < 4 => {
                let raw = match count {
                    ShiftCount::One => 1,
                    ShiftCount::Immediate(imm) => u64::from(imm),
                    ShiftCount::Cl => state.regs[1],
                };
                let (result, flags) = narrow_shift(
                    shift,
                    usize::from(op.width),
                    state.rflags,
                    state.regs[op.dst],
                    raw,
                );
                state.rflags = flags;
                (raw & 31 != 0).then_some(result)
            }
            RegisterOperand::Shift {
                op: shift,
                count,
                dword,
            } => {
                let raw = match count {
                    ShiftCount::One => 1,
                    ShiftCount::Immediate(imm) => u64::from(imm),
                    ShiftCount::Cl => state.regs[1],
                };
                let masked = raw & if dword { 31 } else { 63 };
                if masked == 0 {
                    // A masked zero count leaves flags unchanged and still writes a 32-bit destination.
                    dword.then_some(u64::from(state.regs[op.dst] as u32))
                } else {
                    let lhs = state.regs[op.dst];
                    let result = self.shift(shift, lhs, masked, dword)?;
                    state.rflags = shift_flags(shift, dword, state.rflags, lhs, result, masked);
                    Some(result)
                }
            }
            RegisterOperand::Multiply {
                source,
                immediate,
                dword,
            } => {
                let left = if immediate.is_some() {
                    state.regs[source]
                } else {
                    state.regs[op.dst]
                };
                let right = immediate.unwrap_or(state.regs[source]);
                let result = self.multiply(left, right, dword)?;
                state.rflags = multiply_flags(dword, state.rflags, left, right);
                Some(result)
            }
            RegisterOperand::Exchange { source, dword } => {
                let left = state.regs[op.dst];
                let right = state.regs[source];
                let (left, right) = if dword {
                    (u64::from(left as u32), u64::from(right as u32))
                } else {
                    (left, right)
                };
                state.regs[source] = left;
                Some(right)
            }
            RegisterOperand::ByteSwap { dword } => Some(self.byte_swap(state.regs[op.dst], dword)?),
            RegisterOperand::Convert(ConvertOp::Cbw) => {
                let extended = i16::from(state.regs[0] as i8) as u16 as u64;
                state.regs[0] = (state.regs[0] & !0xffff) | extended;
                None
            }
            RegisterOperand::Convert(ConvertOp::Cwd) => {
                let fill = if (state.regs[0] as i16) < 0 {
                    0xffff
                } else {
                    0
                };
                state.regs[2] = (state.regs[2] & !0xffff) | fill;
                None
            }
            RegisterOperand::Convert(convert) => {
                self.convert(state, convert)?;
                None
            }
        };
        if let Some(value) = value {
            state.regs[op.dst] = merge_width(state.regs[op.dst], value, usize::from(op.width));
        }
        state.rip = op.next_rip;
        Ok(StepOutcome::Native)
    }

    fn effective_address(
        &mut self,
        state: &ScalarState,
        address: &GuestAddress,
        dereference: bool,
        rsp: Option<u64>,
    ) -> Result<u64, String> {
        let reg = |index: usize| {
            if index == RSP {
                rsp.unwrap_or(state.regs[RSP])
            } else {
                state.regs[index]
            }
        };
        let mut value = match address.base {
            AddressBase::Register(index) => reg(index),
            AddressBase::Rip(rip) => rip,
            AddressBase::Absolute => 0,
        };
        if let Some(index) = address.index {
            let entry = self.add_entry(address.shift as usize)?;
            value = self.call_leaf(entry, value, reg(index));
        }
        if address.displacement != 0 || address.index.is_none() {
            let entry = self.add_entry(0)?;
            value = self.call_leaf(entry, value, address.displacement as u64);
        }
        if dereference && address.gs {
            let entry = self.add_entry(0)?;
            value = self.call_leaf(entry, value, state.gs_base);
        }
        Ok(value)
    }

    fn prepare_string(
        &mut self,
        state: &mut ScalarState,
        step: StringStep,
    ) -> Result<StepOutcome, String> {
        let repeated = step.repeat != StringRepeat::Once;
        if repeated && state.regs[1] == 0 {
            state.rip = step.next_rip;
            return Ok(StepOutcome::Native);
        }
        let width = usize::from(step.width);
        let delta = if state.rflags & (1 << 10) != 0 {
            (width as u64).wrapping_neg()
        } else {
            width as u64
        };
        let source = matches!(
            step.kind,
            StringKind::Movs | StringKind::Cmps | StringKind::Lods
        );
        if source && step.gs && state.gs_base == 0 {
            return Ok(StepOutcome::Declined);
        }
        match step.kind {
            StringKind::Stos => {
                let mut resume = string_resume(state, step, delta, None);
                resume.rsi = None;
                Ok(StepOutcome::CheckedWrite(PendingWrite {
                    address: state.regs[7],
                    value: mask_width(state.regs[0], width),
                    width,
                    resume,
                }))
            }
            StringKind::Scas => Ok(StepOutcome::CheckedRead(PendingRead {
                address: state.regs[7],
                width,
                resume: QwordReadResume::Scas { step, delta },
            })),
            StringKind::Movs | StringKind::Cmps | StringKind::Lods => {
                let mut address = state.regs[6];
                if step.gs {
                    let entry = self.add_entry(0)?;
                    address = self.call_leaf(entry, address, state.gs_base);
                }
                let resume = if matches!(step.kind, StringKind::Movs) {
                    QwordReadResume::StringSource {
                        step,
                        dest: state.regs[7],
                        delta,
                    }
                } else if matches!(step.kind, StringKind::Lods) {
                    QwordReadResume::Lods { step, delta }
                } else {
                    QwordReadResume::CmpsSource {
                        step,
                        dest: state.regs[7],
                        delta,
                    }
                };
                Ok(StepOutcome::CheckedRead(PendingRead {
                    address,
                    width,
                    resume,
                }))
            }
        }
    }

    fn prepare_memory(
        &mut self,
        state: &ScalarState,
        step: crate::translate::front::amd64::MemoryStep,
    ) -> Result<StepOutcome, String> {
        if step.address.gs && state.gs_base == 0 {
            return Ok(StepOutcome::Declined);
        }
        if matches!(step.op, MemoryOp::Pop) {
            let entry = self.add_entry(0)?;
            let next_sp = self.call_leaf(entry, state.regs[RSP], 8);
            let address = self.effective_address(state, &step.address, true, Some(next_sp))?;
            return Ok(StepOutcome::CheckedRead(PendingRead {
                address: state.regs[RSP],
                width: 8,
                resume: QwordReadResume::PopMemory {
                    address,
                    next_sp,
                    next_rip: step.next_rip,
                },
            }));
        }
        let address = self.effective_address(state, &step.address, true, None)?;
        let width = usize::from(step.width);
        let resume = QwordResume::plain(step.next_rip);
        Ok(match step.op {
            MemoryOp::Load { dst } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::Register { dst, resume },
            }),
            MemoryOp::Store { src } => StepOutcome::CheckedWrite(PendingWrite {
                address,
                value: state.regs[src],
                width,
                resume,
            }),
            MemoryOp::Alu {
                arithmetic,
                logic,
                source,
                memory_dest,
                reg,
            } => StepOutcome::CheckedModify(PendingModify {
                address,
                width,
                memory_dest,
                reg,
                source: mask_width(alu_value(state, source), width),
                arithmetic,
                logic,
                unary: None,
                shift: None,
                bit: None,
                exchange: None,
                next_rip: step.next_rip,
                flags: state.rflags,
            }),
            MemoryOp::Unary(unary) => StepOutcome::CheckedModify(PendingModify {
                address,
                width,
                memory_dest: true,
                reg: 0,
                source: 0,
                arithmetic: None,
                logic: None,
                unary: Some(unary),
                shift: None,
                bit: None,
                exchange: None,
                next_rip: step.next_rip,
                flags: state.rflags,
            }),
            MemoryOp::Shift { op, count } => {
                let raw = match count {
                    ShiftCount::One => 1,
                    ShiftCount::Immediate(imm) => u64::from(imm),
                    ShiftCount::Cl => state.regs[1],
                };
                StepOutcome::CheckedModify(PendingModify {
                    address,
                    width,
                    memory_dest: true,
                    reg: 0,
                    source: raw,
                    arithmetic: None,
                    logic: None,
                    unary: None,
                    shift: Some((op, raw)),
                    bit: None,
                    exchange: None,
                    next_rip: step.next_rip,
                    flags: state.rflags,
                })
            }
            MemoryOp::Bit {
                set,
                toggle,
                bit,
                relative,
            } => {
                let bits = (step.width as u64) * 8;
                let raw = if relative {
                    state.regs[bit as usize]
                } else {
                    bit
                };
                let (address, bit) = if relative {
                    let signed = match step.width {
                        2 => i64::from(raw as u16 as i16),
                        4 => i64::from(raw as u32 as i32),
                        _ => raw as i64,
                    };
                    let word = signed.div_euclid(bits as i64);
                    let bit = signed.rem_euclid(bits as i64) as u64;
                    let delta = word.wrapping_mul(i64::from(step.width)) as u64;
                    (address.wrapping_add(delta), bit)
                } else {
                    (address, raw % bits)
                };
                StepOutcome::CheckedModify(PendingModify {
                    address,
                    width,
                    memory_dest: true,
                    reg: 0,
                    source: 0,
                    arithmetic: None,
                    logic: None,
                    unary: None,
                    shift: None,
                    bit: Some((set, toggle, bit)),
                    exchange: None,
                    next_rip: step.next_rip,
                    flags: state.rflags,
                })
            }
            MemoryOp::Extend { op, dst, dword } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::Extend {
                    dst,
                    op,
                    dword,
                    resume,
                },
            }),
            MemoryOp::StoreImm { value } => StepOutcome::CheckedWrite(PendingWrite {
                address,
                value,
                width,
                resume,
            }),
            MemoryOp::SetCondition { condition } => {
                let bit = u64::from(self.condition_holds(condition, state.rflags)?);
                StepOutcome::CheckedWrite(PendingWrite {
                    address,
                    value: bit,
                    width: 1,
                    resume,
                })
            }
            MemoryOp::Exchange { reg } => StepOutcome::CheckedModify(PendingModify {
                address,
                width,
                memory_dest: true,
                reg,
                source: state.regs[reg],
                arithmetic: None,
                logic: None,
                unary: None,
                shift: None,
                bit: None,
                exchange: Some(reg),
                next_rip: step.next_rip,
                flags: state.rflags,
            }),
            MemoryOp::Multiply { dst } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::Multiply { dst, width, resume },
            }),
            MemoryOp::BitScan { dst, reverse } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::BitScan {
                    dst,
                    reverse,
                    width,
                    resume,
                },
            }),
            MemoryOp::Jump => StepOutcome::CheckedRead(PendingRead {
                address,
                width: 8,
                resume: QwordReadResume::Jump,
            }),
            MemoryOp::Call => {
                let entry = self.add_entry(0)?;
                let next_sp = self.call_leaf(entry, state.regs[RSP], (-8i64) as u64);
                StepOutcome::CheckedRead(PendingRead {
                    address,
                    width: 8,
                    resume: QwordReadResume::Call {
                        next_rip: step.next_rip,
                        next_sp,
                    },
                })
            }
            MemoryOp::Push => {
                let entry = self.add_entry(0)?;
                let next_sp = self.call_leaf(entry, state.regs[RSP], (-8i64) as u64);
                StepOutcome::CheckedRead(PendingRead {
                    address,
                    width: 8,
                    resume: QwordReadResume::PushMemory {
                        next_sp,
                        next_rip: step.next_rip,
                    },
                })
            }
            MemoryOp::Pop => unreachable!("POP memory is prepared before the shared address path"),
            MemoryOp::Wide { kind } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::Wide {
                    kind,
                    width,
                    next_rip: step.next_rip,
                },
            }),
            MemoryOp::ImulImmediate { dst, immediate } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::ImulImmediate {
                    dst,
                    immediate,
                    width,
                    resume,
                },
            }),
            MemoryOp::Xadd { reg } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::Xadd {
                    reg,
                    address,
                    width,
                    next_rip: step.next_rip,
                },
            }),
            MemoryOp::Cmpxchg { reg } => StepOutcome::CheckedRead(PendingRead {
                address,
                width,
                resume: QwordReadResume::Cmpxchg {
                    reg,
                    address,
                    width,
                    next_rip: step.next_rip,
                },
            }),
            MemoryOp::Cmpxchg8b => StepOutcome::CheckedRead(PendingRead {
                address,
                width: 8,
                resume: QwordReadResume::Cmpxchg8b {
                    address,
                    next_rip: step.next_rip,
                },
            }),
            MemoryOp::Cmov {
                dst,
                condition,
                dword,
            } => {
                let taken = self.condition_holds(condition, state.rflags)?;
                StepOutcome::CheckedRead(PendingRead {
                    address,
                    width,
                    resume: QwordReadResume::Cmov {
                        dst,
                        taken,
                        dword,
                        resume,
                    },
                })
            }
        })
    }

    /// Finish a memory ALU after the runtime read the operand. Compare and test commit here.
    pub fn finish_modify(
        &mut self,
        state: &mut ScalarState,
        modify: PendingModify,
        loaded: u64,
    ) -> Result<Option<PendingWrite>, String> {
        let loaded = mask_width(loaded, modify.width);
        let dword = modify.width != 8;
        if let Some(reg) = modify.exchange {
            return Ok(Some(PendingWrite {
                address: modify.address,
                value: modify.source,
                width: modify.width,
                resume: QwordResume {
                    rip: modify.next_rip,
                    rsp: None,
                    rflags: None,
                    reg: Some((reg, loaded, modify.width)),
                    rbp: None,
                    rsi: None,
                    rdi: None,
                    rcx: None,
                    keep_rip: false,
                    rdx: None,
                },
            }));
        }
        if let Some((set, toggle, bit)) = modify.bit {
            let flags = (modify.flags & !1) | ((loaded >> bit) & 1);
            let updated = if toggle {
                Some(loaded ^ (1 << bit))
            } else {
                set.map(|set| {
                    if set {
                        loaded | (1 << bit)
                    } else {
                        loaded & !(1 << bit)
                    }
                })
            };
            let Some(updated) = updated else {
                state.rflags = flags;
                state.rip = modify.next_rip;
                return Ok(None);
            };
            return Ok(Some(PendingWrite {
                address: modify.address,
                value: updated,
                width: modify.width,
                resume: QwordResume {
                    rip: modify.next_rip,
                    rsp: None,
                    rflags: Some(flags),
                    reg: None,
                    rbp: None,
                    rsi: None,
                    rdi: None,
                    rcx: None,
                    keep_rip: false,
                    rdx: None,
                },
            }));
        }
        if let Some((shift, raw)) = modify.shift {
            if modify.width < 4 {
                let (result, flags) = narrow_shift(shift, modify.width, modify.flags, loaded, raw);
                if raw & 31 == 0 {
                    state.rip = modify.next_rip;
                    return Ok(None);
                }
                return Ok(Some(PendingWrite {
                    address: modify.address,
                    value: result,
                    width: modify.width,
                    resume: QwordResume {
                        rip: modify.next_rip,
                        rsp: None,
                        rflags: Some(flags),
                        reg: None,
                        rbp: None,
                        rsi: None,
                        rdi: None,
                        rcx: None,
                        keep_rip: false,
                        rdx: None,
                    },
                }));
            }
            let masked = raw & if dword { 31 } else { 63 };
            if masked == 0 {
                state.rip = modify.next_rip;
                return Ok(None);
            }
            let result = self.shift(shift, loaded, masked, dword)?;
            let flags = shift_flags(shift, dword, modify.flags, loaded, result, masked);
            return Ok(Some(PendingWrite {
                address: modify.address,
                value: result,
                width: modify.width,
                resume: QwordResume {
                    rip: modify.next_rip,
                    rsp: None,
                    rflags: Some(flags),
                    reg: None,
                    rbp: None,
                    rsi: None,
                    rdi: None,
                    rcx: None,
                    keep_rip: false,
                    rdx: None,
                },
            }));
        }
        if let Some(unary) = modify.unary {
            let result = mask_width(self.unary(unary, loaded, dword)?, modify.width);
            let flags = if modify.width < 4 {
                narrow_unary_flags(unary, modify.width, modify.flags, loaded, result)
            } else {
                unary_flags(unary, dword, modify.flags, loaded, result)
            };
            return Ok(Some(PendingWrite {
                address: modify.address,
                value: result,
                width: modify.width,
                resume: QwordResume {
                    rip: modify.next_rip,
                    rsp: None,
                    rflags: Some(flags),
                    reg: None,
                    rbp: None,
                    rsi: None,
                    rdi: None,
                    rcx: None,
                    keep_rip: false,
                    rdx: None,
                },
            }));
        }
        let (lhs, rhs) = if modify.memory_dest {
            (loaded, mask_width(modify.source, modify.width))
        } else {
            (mask_width(state.regs[modify.reg], modify.width), loaded)
        };
        let (result, flags) = if let Some(operation) = modify.arithmetic {
            let result = if operation.carry_in() {
                let entry = self.carry_entry(operation)?;
                self.call_leaf3(entry, lhs, rhs, modify.flags & 1)
            } else {
                let address = match operation {
                    RegisterArithmetic::Add => self.add_entry(0)?,
                    RegisterArithmetic::Add32 => self.add32_entry()?,
                    RegisterArithmetic::Sub | RegisterArithmetic::Cmp => self.sub_entry()?,
                    _ => self.sub32_entry()?,
                };
                self.call_leaf(address, lhs, rhs)
            };
            let result = mask_width(result, modify.width);
            let flags = if modify.width < 4 {
                narrow_arithmetic_flags(operation, modify.width, modify.flags, lhs, rhs, result)
            } else {
                arithmetic_flags(operation, modify.flags, lhs, rhs, result)
            };
            (result, flags)
        } else {
            let operation = modify.logic.ok_or("memory logic is missing")?;
            let address = self.logic_entry(operation)?;
            let result = mask_width(self.call_leaf(address, lhs, rhs), modify.width);
            let flags = if modify.width < 4 {
                narrow_logic_flags(modify.width, modify.flags, result)
            } else {
                logic_flags(operation, modify.flags, result)
            };
            (result, flags)
        };
        let writes = modify
            .arithmetic
            .map(RegisterArithmetic::writes_destination)
            .unwrap_or_else(|| {
                !matches!(
                    modify.logic,
                    Some(RegisterLogic::Test | RegisterLogic::Test32)
                )
            });
        if !modify.memory_dest {
            if writes {
                state.regs[modify.reg] = merge_width(state.regs[modify.reg], result, modify.width);
            }
            state.rflags = flags;
            state.rip = modify.next_rip;
            return Ok(None);
        }
        if !writes {
            state.rflags = flags;
            state.rip = modify.next_rip;
            return Ok(None);
        }
        Ok(Some(PendingWrite {
            address: modify.address,
            value: result,
            width: modify.width,
            resume: QwordResume {
                rip: modify.next_rip,
                rsp: None,
                rflags: Some(flags),
                reg: None,
                rbp: None,
                rsi: None,
                rdi: None,
                rcx: None,
                keep_rip: false,
                rdx: None,
            },
        }))
    }

    fn add_entry(&mut self, shift: usize) -> Result<usize, String> {
        if let Some(address) = self.add_entries[shift] {
            return Ok(address);
        }
        let address = self.emit_add_leaf(Size::X, shift as u32)?;
        self.add_entries[shift] = Some(address);
        Ok(address)
    }

    // spec: A64A-AMD64-19
    fn add32_entry(&mut self) -> Result<usize, String> {
        if let Some(address) = self.add32_entry {
            return Ok(address);
        }
        let address = self.emit_add_leaf(Size::W, 0)?;
        self.add32_entry = Some(address);
        Ok(address)
    }

    fn emit_add_leaf(&mut self, size: Size, shift: u32) -> Result<usize, String> {
        let x0 = Reg::new(0);
        let x1 = Reg::new(1);
        let mut asm = Asm::new();
        asm.emit(encode::add(size, x0, x0, x1, Shift::Lsl, shift));
        self.publish_leaf(asm)
    }

    fn sub_entry(&mut self) -> Result<usize, String> {
        if let Some(address) = self.sub_entry {
            return Ok(address);
        }
        let address = self.emit_sub_leaf(Size::X)?;
        self.sub_entry = Some(address);
        Ok(address)
    }

    // spec: A64A-AMD64-20
    fn sub32_entry(&mut self) -> Result<usize, String> {
        if let Some(address) = self.sub32_entry {
            return Ok(address);
        }
        let address = self.emit_sub_leaf(Size::W)?;
        self.sub32_entry = Some(address);
        Ok(address)
    }

    fn emit_sub_leaf(&mut self, size: Size) -> Result<usize, String> {
        let x0 = Reg::new(0);
        let mut asm = Asm::new();
        asm.emit(encode::sub(size, x0, x0, Reg::new(1), Shift::Lsl, 0));
        self.publish_leaf(asm)
    }

    // spec: A64A-AMD64-27
    fn copy(&mut self, size: Size, source: u64) -> Result<u64, String> {
        let slot = usize::from(size == Size::X);
        let address = if let Some(address) = self.copy_entries[slot] {
            address
        } else {
            let mut asm = Asm::new();
            asm.emit(encode::mov(size, Reg::new(0), Reg::new(1)));
            let address = self.publish_leaf(asm)?;
            self.copy_entries[slot] = Some(address);
            address
        };
        Ok(self.call_leaf(address, 0, source))
    }

    // spec: A64A-AMD64-29
    fn zero_extend8(&mut self, source: u64) -> Result<u64, String> {
        let address = if let Some(address) = self.zero_extend8_entry {
            address
        } else {
            let mut asm = Asm::new();
            asm.emit(encode::ubfx(Size::W, Reg::new(0), Reg::new(1), 0, 8));
            let address = self.publish_leaf(asm)?;
            self.zero_extend8_entry = Some(address);
            address
        };
        Ok(self.call_leaf(address, 0, source))
    }

    fn logic_entry(&mut self, operation: RegisterLogic) -> Result<usize, String> {
        // AND and TEST compute the same result; only guest writeback differs.
        let slot = operation.leaf_slot();
        if let Some(address) = self.logic_entries[slot] {
            return Ok(address);
        }
        let x0 = Reg::new(0);
        let x1 = Reg::new(1);
        let size = if operation.is_dword() {
            Size::W
        } else {
            Size::X
        };
        let mut asm = Asm::new();
        asm.emit(match operation {
            RegisterLogic::Test
            | RegisterLogic::Test32
            | RegisterLogic::And
            | RegisterLogic::And32 => encode::and(size, x0, x0, x1, Shift::Lsl, 0),
            RegisterLogic::Xor | RegisterLogic::Xor32 => {
                encode::eor(size, x0, x0, x1, Shift::Lsl, 0)
            }
            RegisterLogic::Or | RegisterLogic::Or32 => encode::orr(size, x0, x0, x1, Shift::Lsl, 0),
        });
        let address = self.publish_leaf(asm)?;
        self.logic_entries[slot] = Some(address);
        Ok(address)
    }

    // spec: A64A-AMD64-12 A64A-AMD64-13 A64A-AMD64-14
    fn condition_holds(&mut self, condition: Condition, flags: u64) -> Result<bool, String> {
        Ok(match condition {
            Condition::Flag { flag, invert } => self.flag_condition(flag, flags, invert)? != 0,
            Condition::Above { invert } => {
                let carry = self.flag_condition(ConditionFlag::Carry, flags, false)? != 0;
                let zero = self.flag_condition(ConditionFlag::Zero, flags, false)? != 0;
                (!carry && !zero) ^ invert
            }
            Condition::Less { invert } => {
                let sign = self.flag_condition(ConditionFlag::Sign, flags, false)? != 0;
                let overflow = self.flag_condition(ConditionFlag::Overflow, flags, false)? != 0;
                (sign != overflow) ^ invert
            }
            Condition::Greater { invert } => {
                let zero = self.flag_condition(ConditionFlag::Zero, flags, false)? != 0;
                let sign = self.flag_condition(ConditionFlag::Sign, flags, false)? != 0;
                let overflow = self.flag_condition(ConditionFlag::Overflow, flags, false)? != 0;
                (!zero && sign == overflow) ^ invert
            }
        })
    }

    // spec: A64A-AMD64-12 A64A-AMD64-13
    fn flag_condition(
        &mut self,
        flag: ConditionFlag,
        flags: u64,
        invert: bool,
    ) -> Result<u64, String> {
        let slot = flag as usize;
        let address = if let Some(address) = self.condition_entries[slot] {
            address
        } else {
            let bit = match flag {
                ConditionFlag::Zero => 6,
                ConditionFlag::Carry => 0,
                ConditionFlag::Sign => 7,
                ConditionFlag::Overflow => 11,
                ConditionFlag::Parity => 2,
            };
            let x0 = Reg::new(0);
            let mut asm = Asm::new();
            asm.emit(encode::ubfx(Size::X, x0, x0, bit, 1));
            asm.emit(encode::eor(Size::X, x0, x0, Reg::new(1), Shift::Lsl, 0));
            let address = self.publish_leaf(asm)?;
            self.condition_entries[slot] = Some(address);
            address
        };
        Ok(self.call_leaf(address, flags, u64::from(invert)))
    }

    // spec: A64A-AMD64-14
    fn select(&mut self, old: u64, source: u64, bit: u64) -> Result<u64, String> {
        let address = if let Some(address) = self.select_entry {
            address
        } else {
            let x0 = Reg::new(0);
            let x1 = Reg::new(1);
            let mut asm = Asm::new();
            asm.emit(encode::cmp_imm(Size::X, Reg::new(2), 0, false));
            asm.emit(encode::csel(Size::X, x0, x1, x0, Cond::Ne));
            let address = self.publish_leaf(asm)?;
            self.select_entry = Some(address);
            address
        };
        // SAFETY: the synchronized leaf is live in this cache and uses only
        // the three integer argument registers and the C result register.
        let leaf: extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(address) };
        Ok(leaf(old, source, bit))
    }

    fn move_single_entry(&mut self) -> Result<usize, String> {
        if let Some(address) = self.move_single_entry {
            return Ok(address);
        }
        let mut asm = Asm::new();
        asm.emit(encode::bfi(Size::X, Reg::new(0), Reg::new(1), 0, 32));
        let address = self.publish_leaf(asm)?;
        self.move_single_entry = Some(address);
        Ok(address)
    }

    fn packed_and_not_entry(&mut self) -> Result<usize, String> {
        if let Some(address) = self.packed_and_not_entry {
            return Ok(address);
        }
        let old = Reg::new(0);
        let source = Reg::new(1);
        let mut asm = Asm::new();
        // x86 clears source bits set in the old destination.
        asm.emit(encode::bic(Size::X, old, source, old, Shift::Lsl, 0));
        let address = self.publish_leaf(asm)?;
        self.packed_and_not_entry = Some(address);
        Ok(address)
    }

    fn immediate(&mut self, value: u64) -> Result<u64, String> {
        let keep = self.cache.used();
        let x0 = Reg::new(0);
        let mut asm = Asm::new();
        asm.emit(encode::movz(Size::X, x0, value as u16, 0));
        for shift in [16, 32, 48] {
            let part = (value >> shift) as u16;
            if part != 0 {
                asm.emit(encode::movk(Size::X, x0, part, shift));
            }
        }
        let address = self.publish_leaf(asm)?;
        let result = self.call_leaf(address, 0, 0);
        // The temporary entry is no longer callable once this range is reused.
        self.cache.truncate(keep);
        Ok(result)
    }

    fn carry_entry(&mut self, operation: RegisterArithmetic) -> Result<usize, String> {
        let slot = match operation {
            RegisterArithmetic::Adc => 0,
            RegisterArithmetic::Adc32 => 1,
            RegisterArithmetic::Sbb => 2,
            _ => 3,
        };
        if let Some(address) = self.carry_entries[slot] {
            return Ok(address);
        }
        let size = if operation.is_dword() {
            Size::W
        } else {
            Size::X
        };
        let x0 = Reg::new(0);
        let mut asm = Asm::new();
        if matches!(
            operation,
            RegisterArithmetic::Adc | RegisterArithmetic::Adc32
        ) {
            asm.emit(encode::add(size, x0, x0, Reg::new(1), Shift::Lsl, 0));
            asm.emit(encode::add(size, x0, x0, Reg::new(2), Shift::Lsl, 0));
        } else {
            asm.emit(encode::sub(size, x0, x0, Reg::new(1), Shift::Lsl, 0));
            asm.emit(encode::sub(size, x0, x0, Reg::new(2), Shift::Lsl, 0));
        }
        let address = self.publish_leaf(asm)?;
        self.carry_entries[slot] = Some(address);
        Ok(address)
    }

    fn unary(&mut self, operation: UnaryOp, value: u64, dword: bool) -> Result<u64, String> {
        match operation {
            UnaryOp::Inc => {
                let address = if dword {
                    self.add32_entry()?
                } else {
                    self.add_entry(0)?
                };
                Ok(self.call_leaf(address, value, 1))
            }
            UnaryOp::Dec | UnaryOp::Neg => {
                let address = if dword {
                    self.sub32_entry()?
                } else {
                    self.sub_entry()?
                };
                let lhs = if matches!(operation, UnaryOp::Neg) {
                    0
                } else {
                    value
                };
                let rhs = if matches!(operation, UnaryOp::Neg) {
                    value
                } else {
                    1
                };
                Ok(self.call_leaf(address, lhs, rhs))
            }
            UnaryOp::Not => {
                let slot = usize::from(!dword);
                let address = if let Some(address) = self.unary_entries[slot] {
                    address
                } else {
                    let size = if dword { Size::W } else { Size::X };
                    let mut asm = Asm::new();
                    asm.emit(encode::mvn(size, Reg::new(0), Reg::new(1)));
                    let address = self.publish_leaf(asm)?;
                    self.unary_entries[slot] = Some(address);
                    address
                };
                Ok(self.call_leaf(address, 0, value))
            }
        }
    }

    fn shift(
        &mut self,
        operation: ShiftOp,
        value: u64,
        count: u64,
        dword: bool,
    ) -> Result<u64, String> {
        let bits = if dword { 32 } else { 64 };
        let (slot, amount) = match operation {
            ShiftOp::Shl => (0, count),
            ShiftOp::Shr => (1, count),
            ShiftOp::Sar => (2, count),
            ShiftOp::Ror => (3, count),
            ShiftOp::Rol => (3, bits - count),
        };
        let slot = slot + if dword { 4 } else { 0 };
        let address = if let Some(address) = self.shift_entries[slot] {
            address
        } else {
            let size = if dword { Size::W } else { Size::X };
            let mut asm = Asm::new();
            asm.emit(match operation {
                ShiftOp::Shl => {
                    encode::shiftv(size, Shift::Lsl, Reg::new(0), Reg::new(0), Reg::new(1))
                }
                ShiftOp::Shr => {
                    encode::shiftv(size, Shift::Lsr, Reg::new(0), Reg::new(0), Reg::new(1))
                }
                ShiftOp::Sar => {
                    encode::shiftv(size, Shift::Asr, Reg::new(0), Reg::new(0), Reg::new(1))
                }
                ShiftOp::Rol | ShiftOp::Ror => {
                    encode::rorv(size, Reg::new(0), Reg::new(0), Reg::new(1))
                }
            });
            let address = self.publish_leaf(asm)?;
            self.shift_entries[slot] = Some(address);
            address
        };
        Ok(self.call_leaf(address, value, amount))
    }

    fn extend(&mut self, operation: ExtendOp, source: u64, dword: bool) -> Result<u64, String> {
        let slot = match (operation, dword) {
            (ExtendOp::Zero8, true) => 0,
            (ExtendOp::Zero8, false) => 1,
            (ExtendOp::Zero16, true) => 2,
            (ExtendOp::Zero16, false) => 3,
            (ExtendOp::Sign8, true) => 4,
            (ExtendOp::Sign8, false) => 5,
            (ExtendOp::Sign16, true) => 6,
            (ExtendOp::Sign16, false) => 7,
            (ExtendOp::Sign32, false) => 8,
            (ExtendOp::Sign32, true) => return Err("32-bit MOVSXD is not admitted".into()),
        };
        let address = if let Some(address) = self.extend_entries[slot] {
            address
        } else {
            let size = if dword { Size::W } else { Size::X };
            let mut asm = Asm::new();
            asm.emit(match operation {
                ExtendOp::Zero8 => encode::ubfx(size, Reg::new(0), Reg::new(1), 0, 8),
                ExtendOp::Zero16 => encode::ubfx(size, Reg::new(0), Reg::new(1), 0, 16),
                ExtendOp::Sign8 => encode::sbfx(size, Reg::new(0), Reg::new(1), 0, 8),
                ExtendOp::Sign16 => encode::sbfx(size, Reg::new(0), Reg::new(1), 0, 16),
                ExtendOp::Sign32 => encode::sbfx(Size::X, Reg::new(0), Reg::new(1), 0, 32),
            });
            let address = self.publish_leaf(asm)?;
            self.extend_entries[slot] = Some(address);
            address
        };
        Ok(self.call_leaf(address, 0, source))
    }

    fn multiply(&mut self, left: u64, right: u64, dword: bool) -> Result<u64, String> {
        let slot = usize::from(!dword);
        let address = if let Some(address) = self.multiply_entries[slot] {
            address
        } else {
            let size = if dword { Size::W } else { Size::X };
            let mut asm = Asm::new();
            asm.emit(encode::mul(size, Reg::new(0), Reg::new(0), Reg::new(1)));
            let address = self.publish_leaf(asm)?;
            self.multiply_entries[slot] = Some(address);
            address
        };
        Ok(self.call_leaf(address, left, right))
    }

    fn byte_swap(&mut self, value: u64, dword: bool) -> Result<u64, String> {
        let slot = usize::from(!dword);
        let address = if let Some(address) = self.swap_entries[slot] {
            address
        } else {
            let size = if dword { Size::W } else { Size::X };
            let mut asm = Asm::new();
            asm.emit(encode::rev(size, Reg::new(0), Reg::new(1)));
            let address = self.publish_leaf(asm)?;
            self.swap_entries[slot] = Some(address);
            address
        };
        Ok(self.call_leaf(address, 0, value))
    }

    fn convert(&mut self, state: &mut ScalarState, operation: ConvertOp) -> Result<(), String> {
        let slot = match operation {
            ConvertOp::Cwde => 0,
            ConvertOp::Cdqe => 1,
            ConvertOp::Cdq => 2,
            ConvertOp::Cqo => 3,
            ConvertOp::Cbw | ConvertOp::Cwd => {
                return Err("narrow conversion uses the scalar path".into());
            }
        };
        let address = if let Some(address) = self.convert_entries[slot] {
            address
        } else {
            let mut asm = Asm::new();
            asm.emit(match operation {
                ConvertOp::Cwde => encode::sbfx(Size::W, Reg::new(0), Reg::new(1), 0, 16),
                ConvertOp::Cdqe => encode::sbfx(Size::X, Reg::new(0), Reg::new(1), 0, 32),
                ConvertOp::Cdq => encode::asr_imm(Size::W, Reg::new(0), Reg::new(1), 31),
                ConvertOp::Cqo => encode::asr_imm(Size::X, Reg::new(0), Reg::new(1), 63),
                ConvertOp::Cbw | ConvertOp::Cwd => {
                    return Err("narrow conversion uses the scalar path".into());
                }
            });
            let address = self.publish_leaf(asm)?;
            self.convert_entries[slot] = Some(address);
            address
        };
        match operation {
            ConvertOp::Cwde | ConvertOp::Cdqe => {
                state.regs[0] = self.call_leaf(address, 0, state.regs[0]);
            }
            ConvertOp::Cdq => {
                state.regs[2] = self.call_leaf(address, 0, state.regs[0]);
            }
            ConvertOp::Cqo => {
                state.regs[2] = self.call_leaf(address, 0, state.regs[0]);
            }
            ConvertOp::Cbw | ConvertOp::Cwd => {
                return Err("narrow conversion uses the scalar path".into());
            }
        }
        Ok(())
    }

    fn call_leaf3(&self, address: usize, lhs: u64, rhs: u64, carry: u64) -> u64 {
        // SAFETY: the leaf is live, synchronized and uses only argument registers.
        let leaf: extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(address) };
        leaf(lhs, rhs, carry)
    }

    fn publish_leaf(&mut self, mut asm: Asm) -> Result<usize, String> {
        asm.emit(encode::ret(Reg::LR));
        let address = self
            .cache
            .append(&asm.finish())
            .ok_or("AMD64 register JIT cache is full")?;
        self.cache.sync();
        Ok(address)
    }

    fn call_leaf(&self, address: usize, lhs: u64, rhs: u64) -> u64 {
        // SAFETY: callers use only synchronized, complete leaves in this
        // live cache. Each follows the C register ABI and touches no memory.
        let leaf: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(address) };
        leaf(lhs, rhs)
    }
}

fn add_flags(width: usize, previous: u64, left: u64, right: u64, result: u64) -> u64 {
    if width < 4 {
        narrow_arithmetic_flags(
            RegisterArithmetic::Add32,
            width,
            previous,
            left,
            right,
            result,
        )
    } else {
        arithmetic_flags(
            if width == 4 {
                RegisterArithmetic::Add32
            } else {
                RegisterArithmetic::Add
            },
            previous,
            left,
            right,
            result,
        )
    }
}

fn apply_xadd(state: &mut ScalarState, dst: usize, src: usize, width: usize) {
    let left = mask_width(state.regs[dst], width);
    let right = mask_width(state.regs[src], width);
    let sum = mask_width(left.wrapping_add(right), width);
    state.rflags = add_flags(width, state.rflags, left, right, sum);
    state.regs[src] = merge_width(state.regs[src], left, width);
    state.regs[dst] = merge_width(state.regs[dst], sum, width);
}

fn apply_cmpxchg(state: &mut ScalarState, dst: usize, src: usize, width: usize) {
    let loaded = mask_width(state.regs[dst], width);
    let acc = mask_width(state.regs[0], width);
    state.rflags = compare_flags(width, state.rflags, acc, loaded);
    if loaded == acc {
        state.regs[dst] = merge_width(state.regs[dst], state.regs[src], width);
    } else {
        state.regs[0] = merge_width(state.regs[0], loaded, width);
    }
}

fn compare_flags(width: usize, previous: u64, left: u64, right: u64) -> u64 {
    let left = mask_width(left, width);
    let right = mask_width(right, width);
    let result = mask_width(left.wrapping_sub(right), width);
    if width < 4 {
        narrow_arithmetic_flags(
            RegisterArithmetic::Cmp32,
            width,
            previous,
            left,
            right,
            result,
        )
    } else {
        arithmetic_flags(
            if width == 4 {
                RegisterArithmetic::Cmp32
            } else {
                RegisterArithmetic::Cmp
            },
            previous,
            left,
            right,
            result,
        )
    }
}

fn string_resume(
    state: &ScalarState,
    step: StringStep,
    delta: u64,
    flags: Option<u64>,
) -> QwordResume {
    let mut resume = QwordResume::plain(step.next_rip);
    if matches!(
        step.kind,
        StringKind::Movs | StringKind::Cmps | StringKind::Lods
    ) {
        resume.rsi = Some(state.regs[6].wrapping_add(delta));
    }
    if !matches!(step.kind, StringKind::Lods) {
        resume.rdi = Some(state.regs[7].wrapping_add(delta));
    }
    resume.rflags = flags;
    if step.repeat != StringRepeat::Once {
        let remaining = state.regs[1].wrapping_sub(1);
        resume.rcx = Some(remaining);
        let compared = matches!(step.kind, StringKind::Cmps | StringKind::Scas);
        let zf = flags.unwrap_or(state.rflags) & (1 << 6) != 0;
        let stop = remaining == 0
            || (compared
                && ((step.repeat == StringRepeat::Rep && !zf)
                    || (step.repeat == StringRepeat::Repne && zf)));
        resume.keep_rip = !stop;
    }
    resume
}

fn apply_wide(
    state: &mut ScalarState,
    kind: WideKind,
    width: usize,
    src: u64,
) -> Result<(), ScalarStepError> {
    let (rax, rdx, overflow) = wide_result(state.regs[0], state.regs[2], kind, width, src)?;
    state.regs[0] = rax;
    if let Some(rdx) = rdx {
        state.regs[2] = rdx;
    }
    if let Some(overflow) = overflow {
        let bits = u64::from(overflow);
        state.rflags = (state.rflags & !0x801) | bits | (bits << 11);
    }
    Ok(())
}

fn wide_result(
    rax: u64,
    rdx: u64,
    kind: WideKind,
    width: usize,
    src: u64,
) -> Result<(u64, Option<u64>, Option<bool>), ScalarStepError> {
    match kind {
        WideKind::Mul | WideKind::Imul => {
            let signed = matches!(kind, WideKind::Imul);
            let (next_ax, next_dx, overflow) = match (width, signed) {
                (1, false) => {
                    let prod = u16::from(rax as u8) * u16::from(src as u8);
                    ((rax & !0xffff) | u64::from(prod), None, (prod >> 8) != 0)
                }
                (1, true) => {
                    let prod = i16::from(rax as i8) * i16::from(src as i8);
                    (
                        (rax & !0xffff) | u64::from(prod as u16),
                        None,
                        prod != i16::from(prod as i8),
                    )
                }
                (2, false) => {
                    let prod = u32::from(rax as u16) * u32::from(src as u16);
                    (
                        (rax & !0xffff) | u64::from(prod as u16),
                        Some((rdx & !0xffff) | u64::from((prod >> 16) as u16)),
                        (prod >> 16) != 0,
                    )
                }
                (2, true) => {
                    let prod = i32::from(rax as i16) * i32::from(src as i16);
                    (
                        (rax & !0xffff) | u64::from(prod as u16),
                        Some((rdx & !0xffff) | u64::from((prod >> 16) as u16)),
                        prod != i32::from(prod as i16),
                    )
                }
                (4, false) => {
                    let prod = u64::from(rax as u32) * u64::from(src as u32);
                    (
                        u64::from(prod as u32),
                        Some(u64::from((prod >> 32) as u32)),
                        (prod >> 32) != 0,
                    )
                }
                (4, true) => {
                    let prod = i64::from(rax as i32) * i64::from(src as i32);
                    (
                        u64::from(prod as u32),
                        Some(u64::from((prod >> 32) as u32)),
                        prod != i64::from(prod as i32),
                    )
                }
                (8, false) => {
                    let prod = u128::from(rax) * u128::from(src);
                    (prod as u64, Some((prod >> 64) as u64), (prod >> 64) != 0)
                }
                _ => {
                    let prod = i128::from(rax as i64) * i128::from(src as i64);
                    (
                        prod as u64,
                        Some((prod >> 64) as u64),
                        prod != i128::from(prod as i64),
                    )
                }
            };
            Ok((next_ax, next_dx, Some(overflow)))
        }
        WideKind::Div => divide_unsigned(rax, rdx, width, src),
        WideKind::Idiv => divide_signed(rax, rdx, width, src),
    }
}

fn divide_unsigned(
    rax: u64,
    rdx: u64,
    width: usize,
    src: u64,
) -> Result<(u64, Option<u64>, Option<bool>), ScalarStepError> {
    let fail = ScalarStepError::DivideError;
    match width {
        1 => {
            let divisor = u16::from(src as u8);
            if divisor == 0 {
                return Err(fail);
            }
            let dividend = rax as u16;
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q > u16::from(u8::MAX) {
                return Err(fail);
            }
            Ok((
                (rax & !0xffff) | u64::from(q) | (u64::from(r) << 8),
                None,
                None,
            ))
        }
        2 => {
            let divisor = u32::from(src as u16);
            if divisor == 0 {
                return Err(fail);
            }
            let dividend = (u32::from(rdx as u16) << 16) | u32::from(rax as u16);
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q > u32::from(u16::MAX) {
                return Err(fail);
            }
            Ok((
                (rax & !0xffff) | u64::from(q as u16),
                Some((rdx & !0xffff) | u64::from(r as u16)),
                None,
            ))
        }
        4 => {
            let divisor = u64::from(src as u32);
            if divisor == 0 {
                return Err(fail);
            }
            let dividend = (u64::from(rdx as u32) << 32) | u64::from(rax as u32);
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q > u64::from(u32::MAX) {
                return Err(fail);
            }
            Ok((q, Some(r), None))
        }
        _ => {
            let divisor = u128::from(src);
            if divisor == 0 {
                return Err(fail);
            }
            let dividend = (u128::from(rdx) << 64) | u128::from(rax);
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q > u128::from(u64::MAX) {
                return Err(fail);
            }
            Ok((q as u64, Some(r as u64), None))
        }
    }
}

fn divide_signed(
    rax: u64,
    rdx: u64,
    width: usize,
    src: u64,
) -> Result<(u64, Option<u64>, Option<bool>), ScalarStepError> {
    let fail = ScalarStepError::DivideError;
    match width {
        1 => {
            let divisor = i32::from(src as i8);
            if divisor == 0 {
                return Err(fail);
            }
            let dividend = i32::from(rax as i16);
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q < i32::from(i8::MIN) || q > i32::from(i8::MAX) {
                return Err(fail);
            }
            let al = u64::from((q as i8) as u8);
            let ah = u64::from((r as i8) as u8);
            Ok(((rax & !0xffff) | al | (ah << 8), None, None))
        }
        2 => {
            let divisor = i64::from(src as i16);
            if divisor == 0 {
                return Err(fail);
            }
            let raw = (u32::from(rdx as u16) << 16) | u32::from(rax as u16);
            let dividend = i64::from(raw as i32);
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q < i64::from(i16::MIN) || q > i64::from(i16::MAX) {
                return Err(fail);
            }
            Ok((
                (rax & !0xffff) | u64::from(q as i16 as u16),
                Some((rdx & !0xffff) | u64::from(r as i16 as u16)),
                None,
            ))
        }
        4 => {
            let divisor = i128::from(src as i32);
            if divisor == 0 {
                return Err(fail);
            }
            let raw = (u64::from(rdx as u32) << 32) | u64::from(rax as u32);
            let dividend = i128::from(raw as i64);
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q < i128::from(i32::MIN) || q > i128::from(i32::MAX) {
                return Err(fail);
            }
            Ok((
                u64::from(q as i32 as u32),
                Some(u64::from(r as i32 as u32)),
                None,
            ))
        }
        _ => {
            let divisor = i128::from(src as i64);
            if divisor == 0 {
                return Err(fail);
            }
            let raw = (u128::from(rdx) << 64) | u128::from(rax);
            let dividend = raw as i128;
            if dividend == i128::MIN && divisor == -1 {
                return Err(fail);
            }
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q < i128::from(i64::MIN) || q > i128::from(i64::MAX) {
                return Err(fail);
            }
            Ok((q as i64 as u64, Some(r as i64 as u64), None))
        }
    }
}

fn mask_width(value: u64, width: usize) -> u64 {
    match width {
        1 => value & 0xff,
        2 => value & 0xffff,
        4 => u64::from(value as u32),
        _ => value,
    }
}

fn merge_width(old: u64, value: u64, width: usize) -> u64 {
    match width {
        1 => (old & !0xff) | (value & 0xff),
        2 => (old & !0xffff) | (value & 0xffff),
        4 => u64::from(value as u32),
        _ => value,
    }
}

fn narrow_arithmetic_flags(
    operation: RegisterArithmetic,
    width: usize,
    previous: u64,
    lhs: u64,
    rhs: u64,
    result: u64,
) -> u64 {
    let bits = width * 8;
    let sign = 1u64 << (bits - 1);
    let mask = (1u64 << bits) - 1;
    let carry_in = u64::from(operation.carry_in() && previous & 1 != 0);
    let add = matches!(
        operation,
        RegisterArithmetic::Add32 | RegisterArithmetic::Adc32
    );
    let (carry, overflow) = if add {
        let wide = lhs + rhs + carry_in;
        let overflow = if operation.carry_in() {
            !(lhs ^ rhs) & (lhs ^ result)
        } else {
            (lhs ^ result) & (rhs ^ result)
        };
        (wide > mask, overflow & sign != 0)
    } else {
        (
            lhs < rhs + carry_in,
            (lhs ^ result) & (lhs ^ rhs) & sign != 0,
        )
    };
    (previous & !0x8d5)
        | u64::from(carry)
        | (u64::from((result as u8).count_ones().is_multiple_of(2)) << 2)
        | (u64::from((lhs ^ rhs ^ result) & 0x10 != 0) << 4)
        | (u64::from(result == 0) << 6)
        | (u64::from(result & sign != 0) << 7)
        | (u64::from(overflow) << 11)
}

fn narrow_logic_flags(width: usize, previous: u64, result: u64) -> u64 {
    let sign = 1u64 << (width * 8 - 1);
    (previous & !0x8c5)
        | (u64::from((result as u8).count_ones().is_multiple_of(2)) << 2)
        | (u64::from(result == 0) << 6)
        | (u64::from(result & sign != 0) << 7)
}

fn narrow_unary_flags(
    operation: UnaryOp,
    width: usize,
    previous: u64,
    lhs: u64,
    result: u64,
) -> u64 {
    match operation {
        UnaryOp::Not => previous,
        UnaryOp::Inc => {
            let flags =
                narrow_arithmetic_flags(RegisterArithmetic::Add32, width, previous, lhs, 1, result);
            (flags & !1) | (previous & 1)
        }
        UnaryOp::Dec => {
            let flags =
                narrow_arithmetic_flags(RegisterArithmetic::Sub32, width, previous, lhs, 1, result);
            (flags & !1) | (previous & 1)
        }
        UnaryOp::Neg => {
            narrow_arithmetic_flags(RegisterArithmetic::Sub32, width, previous, 0, lhs, result)
        }
    }
}

fn alu_value(state: &ScalarState, source: AluSource) -> u64 {
    match source {
        AluSource::Register(index) => state.regs[index],
        AluSource::Immediate(value) => value,
    }
}

fn pending_qword(
    state: &ScalarState,
    transfer: QwordTransfer,
    address: u64,
    rip: u64,
    rsp: Option<u64>,
) -> StepOutcome {
    let resume = QwordResume {
        rip,
        rsp,
        rflags: None,
        reg: None,
        rbp: None,
        rsi: None,
        rdi: None,
        rcx: None,
        keep_rip: false,
        rdx: None,
    };
    match transfer {
        QwordTransfer::Read(dst) => StepOutcome::CheckedRead(PendingRead {
            address,
            width: 8,
            resume: QwordReadResume::Register { dst, resume },
        }),
        QwordTransfer::Write(src) => StepOutcome::CheckedWrite(PendingWrite {
            address,
            value: state.regs[src],
            width: 8,
            resume,
        }),
    }
}

// spec: A64A-AMD64-9 A64A-AMD64-10 A64A-AMD64-11 A64A-AMD64-19 A64A-AMD64-20
fn arithmetic_flags(
    operation: RegisterArithmetic,
    previous: u64,
    lhs: u64,
    rhs: u64,
    result: u64,
) -> u64 {
    const ARITHMETIC_FLAGS: u64 = 0x8d5; // OF, SF, ZF, AF, PF and CF.
    let bit = |set, pos| u64::from(set) << pos;
    let (lhs, rhs, sign) = if operation.is_dword() {
        (u64::from(lhs as u32), u64::from(rhs as u32), 1 << 31)
    } else {
        (lhs, rhs, 1 << 63)
    };
    let carry_in = u64::from(operation.carry_in() && previous & 1 != 0);
    let (carry, overflow) = match operation {
        RegisterArithmetic::Add
        | RegisterArithmetic::Add32
        | RegisterArithmetic::Adc
        | RegisterArithmetic::Adc32 => {
            let wide = u128::from(lhs) + u128::from(rhs) + u128::from(carry_in);
            let mask = if operation.is_dword() {
                u128::from(u32::MAX)
            } else {
                u128::from(u64::MAX)
            };
            let overflow = if operation.carry_in() {
                !(lhs ^ rhs) & (lhs ^ result)
            } else {
                (lhs ^ result) & (rhs ^ result)
            };
            (wide > mask, overflow)
        }
        RegisterArithmetic::Sub
        | RegisterArithmetic::Sub32
        | RegisterArithmetic::Sbb
        | RegisterArithmetic::Sbb32
        | RegisterArithmetic::Cmp
        | RegisterArithmetic::Cmp32 => (
            u128::from(lhs) < u128::from(rhs) + u128::from(carry_in),
            (lhs ^ result) & (lhs ^ rhs),
        ),
    };
    (previous & !ARITHMETIC_FLAGS)
        | bit(carry, 0)
        | bit((result as u8).count_ones().is_multiple_of(2), 2)
        | bit((lhs ^ rhs ^ result) & 0x10 != 0, 4)
        | bit(result == 0, 6)
        | bit(result & sign != 0, 7)
        | bit(overflow & sign != 0, 11)
}

fn unary_flags(operation: UnaryOp, dword: bool, previous: u64, lhs: u64, result: u64) -> u64 {
    match operation {
        UnaryOp::Not => previous,
        UnaryOp::Inc => {
            let flags = arithmetic_flags(
                if dword {
                    RegisterArithmetic::Add32
                } else {
                    RegisterArithmetic::Add
                },
                previous,
                lhs,
                1,
                result,
            );
            (flags & !1) | (previous & 1)
        }
        UnaryOp::Dec => {
            let flags = arithmetic_flags(
                if dword {
                    RegisterArithmetic::Sub32
                } else {
                    RegisterArithmetic::Sub
                },
                previous,
                lhs,
                1,
                result,
            );
            (flags & !1) | (previous & 1)
        }
        UnaryOp::Neg => arithmetic_flags(
            if dword {
                RegisterArithmetic::Sub32
            } else {
                RegisterArithmetic::Sub
            },
            previous,
            0,
            lhs,
            result,
        ),
    }
}

fn shift_flags(
    operation: ShiftOp,
    dword: bool,
    previous: u64,
    lhs: u64,
    result: u64,
    count: u64,
) -> u64 {
    let bits = if dword { 32 } else { 64 };
    let mask = if dword { u64::from(u32::MAX) } else { u64::MAX };
    let lhs = lhs & mask;
    let sign = 1 << (bits - 1);
    let bit = |set, pos| u64::from(set) << pos;
    match operation {
        ShiftOp::Rol | ShiftOp::Ror => {
            let carry = if matches!(operation, ShiftOp::Rol) {
                result & 1
            } else {
                (result >> (bits - 1)) & 1
            };
            let mut flags = (previous & !1) | carry;
            if count == 1 {
                let overflow = if matches!(operation, ShiftOp::Rol) {
                    ((result >> (bits - 1)) & 1) ^ carry
                } else {
                    ((result >> (bits - 1)) ^ (result >> (bits - 2))) & 1
                };
                flags = (flags & !(1 << 11)) | (overflow << 11);
            }
            flags
        }
        ShiftOp::Shl | ShiftOp::Shr | ShiftOp::Sar => {
            let carry = match operation {
                ShiftOp::Shl => (lhs >> (bits - count)) & 1,
                ShiftOp::Shr | ShiftOp::Sar => (lhs >> (count - 1)) & 1,
                _ => 0,
            };
            let mut defined = 0x0c5; // SF, ZF, PF and CF; AF and OF stay unless the count is 1.
            let mut flags = carry
                | bit((result as u8).count_ones().is_multiple_of(2), 2)
                | bit(result & mask == 0, 6)
                | bit(result & sign != 0, 7);
            if count == 1 {
                defined |= 1 << 11;
                let overflow = match operation {
                    ShiftOp::Shl => ((result & sign != 0) as u64) ^ carry,
                    ShiftOp::Shr => (lhs & sign != 0) as u64,
                    _ => 0,
                };
                flags |= overflow << 11;
            }
            (previous & !defined) | flags
        }
    }
}

fn narrow_shift(
    operation: ShiftOp,
    width: usize,
    previous: u64,
    value: u64,
    raw_count: u64,
) -> (u64, u64) {
    let bits = (width * 8) as u32;
    let mask = (1u64 << bits) - 1;
    let value = value & mask;
    let count = (raw_count & 31) as u32;
    if count == 0 {
        return (value, previous);
    }
    let sign = 1u64 << (bits - 1);
    let (result, carry) = match operation {
        ShiftOp::Shl => {
            let result = if count >= bits {
                0
            } else {
                (value << count) & mask
            };
            let carry = if count > bits {
                0
            } else {
                (value >> (bits - count)) & 1
            };
            (result, carry)
        }
        ShiftOp::Shr => {
            let result = if count >= bits { 0 } else { value >> count };
            let carry = if count > bits {
                0
            } else {
                (value >> (count - 1)) & 1
            };
            (result, carry)
        }
        ShiftOp::Sar => {
            let signed = if value & sign != 0 {
                value | !mask
            } else {
                value
            } as i64;
            let result = (signed >> count.min(bits - 1)) as u64 & mask;
            let carry = (value >> (count - 1).min(bits - 1)) & 1;
            (result, carry)
        }
        ShiftOp::Rol | ShiftOp::Ror => {
            let amount = count % bits;
            let result = if amount == 0 {
                value
            } else if matches!(operation, ShiftOp::Rol) {
                ((value << amount) | (value >> (bits - amount))) & mask
            } else {
                ((value >> amount) | (value << (bits - amount))) & mask
            };
            let carry = if matches!(operation, ShiftOp::Rol) {
                result & 1
            } else {
                (result >> (bits - 1)) & 1
            };
            (result, carry)
        }
    };
    let bit = |set, pos| u64::from(set) << pos;
    match operation {
        ShiftOp::Rol | ShiftOp::Ror => {
            let mut flags = (previous & !1) | carry;
            if count == 1 {
                let overflow = if matches!(operation, ShiftOp::Rol) {
                    ((result >> (bits - 1)) & 1) ^ carry
                } else {
                    ((result >> (bits - 1)) ^ (result >> (bits - 2))) & 1
                };
                flags = (flags & !(1 << 11)) | (overflow << 11);
            }
            (result, flags)
        }
        ShiftOp::Shl | ShiftOp::Shr | ShiftOp::Sar => {
            let mut defined = 0x0c5;
            let mut flags = carry
                | bit((result as u8).count_ones().is_multiple_of(2), 2)
                | bit(result == 0, 6)
                | bit(result & sign != 0, 7);
            if count == 1 {
                defined |= 1 << 11;
                let overflow = match operation {
                    ShiftOp::Shl => u64::from(result & sign != 0) ^ carry,
                    ShiftOp::Shr => u64::from(value & sign != 0),
                    _ => 0,
                };
                flags |= overflow << 11;
            }
            (result, (previous & !defined) | flags)
        }
    }
}

fn multiply_flags_width(width: usize, previous: u64, left: u64, right: u64) -> u64 {
    if width == 2 {
        let product = i32::from(left as u16 as i16) * i32::from(right as u16 as i16);
        let overflow = product != i32::from(product as i16);
        let bits = u64::from(overflow);
        return (previous & !0x801) | bits | (bits << 11);
    }
    multiply_flags(width != 8, previous, left, right)
}

fn multiply_flags(dword: bool, previous: u64, left: u64, right: u64) -> u64 {
    let overflow = if dword {
        i64::from(left as u32 as i32) * i64::from(right as u32 as i32)
            != i64::from((left as u32).wrapping_mul(right as u32) as i32)
    } else {
        i128::from(left as i64) * i128::from(right as i64)
            != i128::from((left as i64).wrapping_mul(right as i64))
    };
    let bits = u64::from(overflow);
    (previous & !0x801) | bits | (bits << 11)
}

// spec: A64A-AMD64-17 A64A-AMD64-23
fn logic_flags(operation: RegisterLogic, previous: u64, result: u64) -> u64 {
    // CF/OF clear; AF is undefined and kept, as in the interpreter.
    const LOGIC_FLAGS: u64 = 0x8c5; // OF, SF, ZF, PF and CF.
    let sign = if operation.is_dword() {
        1 << 31
    } else {
        1 << 63
    };
    (previous & !LOGIC_FLAGS)
        | (u64::from((result as u8).count_ones().is_multiple_of(2)) << 2)
        | (u64::from(result == 0) << 6)
        | (u64::from(result & sign != 0) << 7)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: A64A-AMD64-7
    #[test]
    fn native_scaled_lea_matches_the_scalar_step_with_overlaps_and_wrapping() {
        let mut jit = RegisterJit::new().unwrap();
        for shift in 0..4 {
            for dst in [0, 1, 2] {
                // r8 (base), r9, r10 (index)
                let bytes = [0x4f, 0x8d, 0x04 | dst << 3, 0x10 | shift << 6];
                let mut state = ScalarState::new(0x1_1234_0000);
                state.regs[8] = u64::MAX - 31;
                state.regs[9] = 0x1234_5678_0123_4567;
                state.regs[10] = 0x0102_0304_0506_0708;
                state.rflags = 0xed7;
                state.xmm[0] = [0x5a; 16];
                let mut reference = state.clone();
                reference.step_scalar(&bytes).unwrap();
                assert!(jit.step(&mut state, &bytes).unwrap());
                assert_eq!(state, reference);
            }
            let entry = jit.add_entries[usize::from(shift)].unwrap();
            assert_eq!(jit.cache.word(entry + 4), encode::ret(Reg::LR));
        }
        assert_eq!(jit.cache.used(), 4 * 2 * 4);
    }

    // spec: A64A-AMD64-8
    #[test]
    fn native_mov_imm64_reuses_scratch_without_changing_existing_lea() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs[8] = 0x1_2000_0000;
        state.regs[10] = 7;
        state.rflags = 0xed7;
        state.xmm[0] = [0x5a; 16];
        let lea = [0x4f, 0x8d, 0x0c, 0x90]; // lea r9, [r8 + r10*4]
        assert!(jit.step(&mut state, &lea).unwrap());
        let entry = jit.add_entries[2].unwrap();
        let scratch = jit.cache.next();
        let instructions = [0x1234_0000_9888_4321u64, u64::MAX, 0, 0x1_abc0_1234];
        for value in instructions {
            let mut bytes = [0x49, 0xb9, 0, 0, 0, 0, 0, 0, 0, 0]; // mov r9, imm64
            bytes[2..].copy_from_slice(&value.to_le_bytes());
            let mut reference = state.clone();
            reference.step_scalar(&bytes).unwrap();
            assert!(jit.step(&mut state, &bytes).unwrap());
            assert_eq!(state, reference);
            assert_eq!(state.regs[9], value);
            assert_eq!(jit.cache.next(), scratch);
        }
        let mut reference = state.clone();
        reference.step_scalar(&lea).unwrap();
        assert!(jit.step(&mut state, &lea).unwrap());
        assert_eq!(state, reference);
        assert_eq!(jit.add_entries[2], Some(entry));
    }

    // spec: A64A-AMD64-32
    #[test]
    fn native_mov_imm32_zero_extends_and_matches_the_scalar_step() {
        let mut jit = RegisterJit::new().unwrap();
        for dst in (0u8..16).filter(|&reg| reg != 4) {
            for value in [0u32, 9, 0x8000_0000, u32::MAX] {
                let rex = 0x40 | (dst >> 3);
                let mut bytes = vec![rex, 0xb8 | (dst & 7)];
                if rex == 0x40 {
                    bytes.remove(0);
                }
                bytes.extend_from_slice(&value.to_le_bytes());
                let mut state = ScalarState::new(0x1_2345_0000);
                state.regs[usize::from(dst)] = 0xabcd_0123_4567_89ff;
                state.xmm[0] = [0x5a; 16];
                state.rflags = 0xed7;
                let mut reference = state.clone();
                reference.step_scalar(&bytes).unwrap();
                assert!(jit.step(&mut state, &bytes).unwrap());
                assert_eq!(state.regs[usize::from(dst)], u64::from(value));
                assert_eq!(state, reference);
            }
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-32
    #[test]
    fn native_mov_imm32_declines_stack_memory_and_other_widths() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs[0] = 0x9876_5432_0123_4567;
        let before = state.clone();
        for bytes in [
            &[0xbc, 1, 0, 0, 0][..],   // mov esp, 1
            &[0xc7, 0xc0, 1, 0, 0, 0], // mov eax, 1 via C7
            &[0xc7, 0x00, 1, 0, 0, 0], // mov dword [rax], 1
            &[0x40, 0xb8, 1, 0, 0, 0], // empty REX
        ] {
            assert!(!jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-27
    #[test]
    fn native_register_copies_match_scalar_at_both_widths() {
        let mut jit = RegisterJit::new().unwrap();
        for dst in (0u8..16).filter(|&reg| reg != 4) {
            for source in (0u8..16).filter(|&reg| reg != 4) {
                for value in [0, 0x1234_5678_0000_0000, 0xabcd_efab_8000_0000, u64::MAX] {
                    for wide in [false, true] {
                        let rex = 0x40 | ((source & 8) >> 1) | (dst >> 3) | (u8::from(wide) << 3);
                        let bytes = [rex, 0x89, 0xc0 | ((source & 7) << 3) | (dst & 7)];
                        let bytes = &bytes[usize::from(rex == 0x40)..];
                        let mut state = ScalarState::new(0x1_2345_0000);
                        state.regs[usize::from(dst)] = 0xabcd_0123_4567_89ff;
                        state.regs[usize::from(source)] = value;
                        state.xmm[0] = [0x5a; 16];
                        state.rflags = 0xed7;
                        let mut reference = state.clone();
                        reference.step_scalar(bytes).unwrap();

                        assert!(jit.step(&mut state, bytes).unwrap());
                        assert_eq!(
                            state.regs[usize::from(dst)],
                            if wide { value } else { u64::from(value as u32) }
                        );
                        assert_eq!(state, reference);
                    }
                }
            }
        }
        for (slot, word) in [0x2a01_03e0, 0xaa01_03e0].into_iter().enumerate() {
            let entry = jit.copy_entries[slot].unwrap();
            assert_eq!(jit.cache.word(entry), word); // mov w0, w1 / mov x0, x1
            assert_eq!(jit.cache.word(entry + 4), encode::ret(Reg::LR));
        }
        assert_eq!(jit.cache.used(), 2 * 8);
        for bytes in [&[0x48, 0x89, 0xe5][..], &[0x48, 0x89, 0xec]] {
            let mut state = ScalarState::new(0x1_2345_0000);
            state.regs[4] = 0x0000_7fff_ffff_f000;
            state.regs[5] = 0x0000_7fff_ffff_e000;
            state.rflags = 0xed7;
            let mut reference = state.clone();
            reference.step_scalar(bytes).unwrap();
            assert!(jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, reference);
        }
    }

    // spec: A64A-AMD64-27
    #[test]
    fn native_register_copies_decline_unsupported_encodings_unchanged() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs[0] = 0x9876_5432_0123_4567;
        state.regs[1] = 0x1234_5678_abcd_efab;
        let initial = state.clone();
        for bytes in [
            &[0x89, 0xe0][..],         // ESP source
            &[0x89, 0xc4],             // ESP destination
            &[0x89, 0x08],             // memory
            &[0x8b, 0xc1],             // reverse opcode
            &[0x40, 0x89, 0xc8],       // redundant REX
            &[0x42, 0x89, 0xc8],       // redundant REX.X
            &[0x88, 0xe0],             // AH source
            &[0x89],                   // incomplete ModRM
            &[0x48, 0x89, 0xe0],       // RSP source
            &[0x48, 0x89, 0xc4],       // RSP destination
            &[0x48, 0x89, 0x08],       // unsupported memory
            &[0x48, 0x89, 0x48, 0x08], // checked store is not a register copy
            &[0x48, 0x8b, 0xc1],       // reverse opcode
            &[0x4a, 0x89, 0xc8],       // redundant REX.X
            &[0x40, 0x48, 0x89, 0xc8], // redundant REX before REX.W
            &[0x66, 0x48, 0x89, 0xc8], // redundant legacy prefix
            &[0x48, 0x89],             // incomplete ModRM
        ] {
            assert!(!jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, initial);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-29
    #[test]
    fn native_movzx8_extracts_the_low_byte_without_touching_other_state() {
        let mut jit = RegisterJit::new().unwrap();
        for (bytes, dst, source) in [
            (&[0x0f, 0xb6, 0xc1][..], 0, 1),    // CL to EAX
            (&[0x0f, 0xb6, 0xc0], 0, 0),        // AL to EAX
            (&[0x40, 0x0f, 0xb6, 0xcd], 1, 5),  // BPL to ECX
            (&[0x40, 0x0f, 0xb6, 0xce], 1, 6),  // SIL to ECX
            (&[0x44, 0x0f, 0xb6, 0xcf], 9, 7),  // DIL to R9D
            (&[0x41, 0x0f, 0xb6, 0xc4], 0, 12), // R12B to EAX
            (&[0x45, 0x0f, 0xb6, 0xca], 9, 10), // R10B to R9D
        ] {
            for low in [0, 0x7f, 0x80, 0xff] {
                let mut state = ScalarState::new(0x1_2345_0000);
                state.regs[dst] = 0xabcd_0123_4567_89ff;
                state.regs[source] = 0x1234_abcd_9876_5400 | low;
                state.rflags = 0xed7;
                state.xmm[0] = [0x5a; 16];
                state.mxcsr = 0x2041;
                let mut scalar = state.clone();
                scalar.step_scalar(bytes).unwrap();
                assert!(jit.step(&mut state, bytes).unwrap());
                assert_eq!(state.regs[dst], low);
                assert_eq!(state, scalar);
            }
        }
        let entry = jit.zero_extend8_entry.unwrap();
        assert_eq!(jit.cache.word(entry), 0x5300_1c20); // ubfx w0, w1, #0, #8
        assert_eq!(jit.cache.word(entry + 4), encode::ret(Reg::LR));
        assert_eq!(jit.cache.used(), 8);
    }

    // spec: A64A-AMD64-29
    #[test]
    fn native_movzx8_declines_other_ordinary_forms_unchanged() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs[0] = 0x9876_5432_0123_4567;
        state.regs[1] = 0x1234_5678_abcd_efab;
        let original = state.clone();
        for bytes in [
            &[0x0f, 0xb6, 0xc4][..],   // AH
            &[0x44, 0x0f, 0xb6, 0xcc], // SPL
            &[0x0f, 0xb6, 0xe1],       // ESP destination
            &[0x0f, 0xb6, 0x01],       // memory
            &[0x40, 0x0f, 0xb6, 0xc1], // redundant REX
            &[0x42, 0x0f, 0xb6, 0xc1], // redundant REX.X
            &[0x66, 0x0f, 0xb6, 0xc1], // 16-bit destination
        ] {
            assert!(!jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, original);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-9
    #[test]
    fn native_add_matches_scalar_flags_at_64_bit_boundaries_and_aliases() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.xmm[0] = [0x5a; 16];
        let keep = !0x8d5u64;
        let sign = 1u64 << 63;
        for (bytes, dst, src, lhs, rhs, sum, flags) in [
            ([0x48, 0x01, 0xc8], 0, 1, 0, 0, 0, 0x44),
            ([0x48, 0x01, 0xc8], 0, 1, u64::MAX, 1, 0, 0x55),
            ([0x48, 0x01, 0xc8], 0, 1, sign - 1, 1, sign, 0x894),
            ([0x48, 0x01, 0xc8], 0, 1, sign, u64::MAX, sign - 1, 0x805),
            ([0x48, 0x01, 0xc8], 0, 1, 15, 1, 16, 0x10),
            ([0x48, 0x01, 0xc8], 0, 1, 254, 1, 255, 0x04),
            (
                [0x48, 0x01, 0xc8],
                0,
                1,
                0x1_0000_000a,
                17,
                0x1_0000_001b,
                0x04,
            ),
            ([0x4d, 0x01, 0xc9], 9, 9, sign, sign, 0, 0x845),
        ] {
            state.regs[dst] = lhs;
            state.regs[src] = rhs;
            state.rflags = u64::MAX;
            let mut reference = state.clone();
            reference.step_scalar(&bytes).unwrap();
            assert!(jit.step(&mut state, &bytes).unwrap());
            assert_eq!(state, reference, "{lhs:#x} + {rhs:#x}");
            assert_eq!((state.regs[dst], state.rflags), (sum, keep | flags));
        }
        assert_eq!(jit.cache.used(), 2 * 4);
    }

    // spec: A64A-AMD64-10
    #[test]
    fn native_sub_matches_scalar_flags_at_64_bit_boundaries_and_aliases() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.xmm[0] = [0x5a; 16];
        let sign = 1u64 << 63;
        for (lhs, rhs, difference, defined) in [
            (0, 0, 0, 0x44),
            (0, 1, u64::MAX, 0x95),
            (sign, 1, sign - 1, 0x814),
            (sign - 1, u64::MAX, sign, 0x885),
            (16, 1, 15, 0x14),
            (3, 2, 1, 0),
            (0x1_0000_002c, 17, 0x1_0000_001b, 0x04),
        ] {
            let bytes = [0x48, 0x29, 0xc8]; // sub rax, rcx
            state.regs[0] = lhs;
            state.regs[1] = rhs;
            state.rflags = u64::MAX;
            let mut reference = state.clone();
            reference.step_scalar(&bytes).unwrap();
            assert!(jit.step(&mut state, &bytes).unwrap());
            assert_eq!(state, reference, "{lhs:#x} - {rhs:#x}");
            assert_eq!(
                (state.regs[0], state.rflags),
                (difference, !0x8d5u64 | defined)
            );
        }

        let bytes = [0x4d, 0x29, 0xc9]; // sub r9, r9
        state.regs[9] = sign;
        state.rflags = 2;
        let mut reference = state.clone();
        reference.step_scalar(&bytes).unwrap();
        assert!(jit.step(&mut state, &bytes).unwrap());
        assert_eq!(state, reference);
        assert_eq!((state.regs[9], state.rflags), (0, 0x46));
        assert_eq!(jit.cache.used(), 2 * 4);
    }

    // spec: A64A-AMD64-9 A64A-AMD64-10
    #[test]
    fn native_rsp_immediate_adjustments_match_the_scalar_step() {
        let mut jit = RegisterJit::new().unwrap();
        for bytes in [
            &[0x48, 0x83, 0xec, 56][..],           // sub rsp, 56
            &[0x48, 0x81, 0xec, 0x88, 0, 0, 0],    // sub rsp, 136
            &[0x48, 0x81, 0xec, 0x00, 0x10, 0, 0], // sub rsp, 4096
            &[0x48, 0x83, 0xc4, 56],               // add rsp, 56
            &[0x48, 0x81, 0xc4, 0x88, 0, 0, 0],    // add rsp, 136
            &[0x48, 0x81, 0xc4, 0x00, 0x10, 0, 0], // add rsp, 4096
        ] {
            let mut state = ScalarState::new(0x1_2345_0000);
            state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_de00 + i as u64);
            state.regs[RSP] = 0x0000_7fff_ffff_f000;
            state.rflags = 0xed7;
            state.xmm[0] = [0x5a; 16];
            let mut reference = state.clone();
            reference.step_scalar(bytes).unwrap();
            assert!(jit.step(&mut state, bytes).unwrap(), "{bytes:02x?}");
            assert_eq!(state, reference, "{bytes:02x?}");
        }
    }

    // spec: A64A-AMD64-11
    #[test]
    fn native_cmp_matches_scalar_flags_without_any_register_write() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs = std::array::from_fn(|i| 0x1_2345_0000 + i as u64);
        state.xmm[0] = [0x5a; 16];
        let sign = 1u64 << 63;
        for (lhs, rhs, defined) in [
            (0, 0, 0x44),
            (0, 1, 0x95),
            (sign, 1, 0x814),
            (sign - 1, u64::MAX, 0x885),
            (16, 1, 0x14),
            (3, 2, 0),
            (0x1_0000_002c, 17, 0x04),
        ] {
            let bytes = [0x48, 0x39, 0xc8]; // cmp rax, rcx
            state.regs[0] = lhs;
            state.regs[1] = rhs;
            state.rflags = u64::MAX;
            let before_regs = state.regs;
            let mut reference = state.clone();
            reference.step_scalar(&bytes).unwrap();
            assert!(jit.step(&mut state, &bytes).unwrap());
            assert_eq!(state, reference, "{lhs:#x} cmp {rhs:#x}");
            assert_eq!(state.regs, before_regs);
            assert_eq!(state.rflags, !0x8d5u64 | defined);
        }

        let bytes = [0x4d, 0x39, 0xc9]; // cmp r9, r9
        state.regs[9] = sign;
        state.rflags = 2;
        let mut reference = state.clone();
        reference.step_scalar(&bytes).unwrap();
        assert!(jit.step(&mut state, &bytes).unwrap());
        assert_eq!(state, reference);
        assert_eq!((state.regs[9], state.rflags), (sign, 0x46));
        assert_eq!(jit.cache.used(), 2 * 4);
    }

    // spec: A64A-AMD64-12
    #[test]
    fn native_setcc_writes_only_the_decoded_low_byte_and_keeps_flags() {
        let mut jit = RegisterJit::new().unwrap();
        for (dst, flag, invert, bytes) in [
            (0, 0x40, false, &[0x0f, 0x94, 0xc0][..]),   // sete al
            (0, 0x40, true, &[0x0f, 0x95, 0xc0][..]),    // setne al
            (5, 0x40, false, &[0x40, 0x0f, 0x94, 0xc5]), // sete bpl
            (7, 0x40, true, &[0x40, 0x0f, 0x95, 0xc7]),  // setne dil
            (9, 0x40, false, &[0x41, 0x0f, 0x94, 0xc1]), // sete r9b
            (15, 0x40, true, &[0x41, 0x0f, 0x95, 0xc7]), // setne r15b
            (0, 1, false, &[0x0f, 0x92, 0xc0][..]),      // setb al
            (0, 1, true, &[0x0f, 0x93, 0xc0][..]),       // setae al
            (5, 1, false, &[0x40, 0x0f, 0x92, 0xc5]),    // setb bpl
            (7, 1, true, &[0x40, 0x0f, 0x93, 0xc7]),     // setae dil
            (9, 1, false, &[0x41, 0x0f, 0x92, 0xc1]),    // setb r9b
            (15, 1, true, &[0x41, 0x0f, 0x93, 0xc7]),    // setae r15b
        ] {
            for flags in [0, 1, 0x40, 0x41] {
                let mut state = ScalarState::new(0x1_2345_0000);
                state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dea0 + i as u64);
                state.rflags = (0x8d7 & !0x41) | flags;
                state.xmm[0] = [0x5a; 16];
                let prior = state.regs[dst];
                let mut reference = state.clone();
                reference.step_scalar(bytes).unwrap();
                assert!(jit.step(&mut state, bytes).unwrap());
                assert_eq!(state, reference);
                let bit = u64::from((flags & flag != 0) ^ invert);
                assert_eq!(state.regs[dst], (prior & !0xff) | bit);
            }
        }
        assert_eq!(jit.cache.used(), 2 * 3 * 4);
    }

    // spec: A64A-AMD64-13
    #[test]
    fn native_short_conditions_match_scalar_taken_and_fallthrough_in_both_directions() {
        let mut jit = RegisterJit::new().unwrap();
        for (opcode, flag, invert) in [
            (0x74, 0x40, false),
            (0x75, 0x40, true),
            (0x72, 1, false),
            (0x73, 1, true),
        ] {
            for displacement in [-17i8, 13] {
                for flags in [0, 1, 0x40, 0x41] {
                    let rip = 0x1_2345_1000;
                    let bytes = [opcode, displacement as u8];
                    let mut state = ScalarState::new(rip);
                    state.regs[0] = 0x1234_5678_9abc_def0;
                    state.xmm[0] = [0x5a; 16];
                    state.rflags = (0x893 & !0x41) | flags;
                    let mut reference = state.clone();
                    reference.step_scalar(&bytes).unwrap();
                    assert!(jit.step(&mut state, &bytes).unwrap());
                    assert_eq!(state, reference);
                    let relative = if (flags & flag != 0) ^ invert {
                        i64::from(displacement)
                    } else {
                        0
                    };
                    assert_eq!(state.rip, (rip + 2).wrapping_add_signed(relative));
                }
            }
        }
        assert_eq!(jit.cache.used(), 2 * 3 * 4);
    }

    // spec: A64A-AMD64-13
    #[test]
    fn native_short_condition_validates_only_a_taken_target_before_committing() {
        let mut jit = RegisterJit::new().unwrap();
        for (opcode, flag) in [(0x74, 0x40), (0x72, 1)] {
            let mut state = ScalarState::new(0x7fff_ffff_fffb);
            let bytes = [opcode, 4];
            state.rflags |= flag;
            let mut reference = state.clone();
            let error = reference.step_scalar(&bytes).unwrap_err();
            assert_eq!(
                jit.step(&mut state, &bytes).unwrap_err(),
                format!("{error:?}")
            );
            assert_eq!(state, reference);
            assert_eq!(state.rip, 0x7fff_ffff_fffb);

            state.rflags &= !flag;
            reference = state.clone();
            reference.step_scalar(&bytes).unwrap();
            assert!(jit.step(&mut state, &bytes).unwrap());
            assert_eq!(state, reference);
            assert_eq!(state.rip, 0x7fff_ffff_fffd);
        }
    }

    // spec: A64A-AMD64-18
    #[test]
    fn native_direct_short_jump_matches_scalar_target_and_state() {
        let mut jit = RegisterJit::new().unwrap();
        for (rip, displacement) in [
            (0x1_2345_6789, -128_i8),
            (0x1_2345_6789, 127),
            (0x1_2345_6789, 0),
            (u64::MAX - 4, 6),     // wraps to a canonical low address
            (0x7fff_ffff_fffb, 4), // enters the noncanonical gap
        ] {
            let bytes = [0xeb, displacement as u8];
            let mut state = ScalarState::new(rip);
            state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
            state.rflags = 0xed7;
            state.xmm[0] = [0x5a; 16];
            state.mxcsr = 0x2041;
            let mut scalar = state.clone();
            let oracle = scalar.step_scalar(&bytes);
            let native = jit.step(&mut state, &bytes);
            match oracle {
                Ok(_) => assert!(native.unwrap()),
                Err(error) => assert_eq!(native.unwrap_err(), format!("{error:?}")),
            }
            assert_eq!(state, scalar);
        }
        assert_eq!(jit.cache.used(), 8); // existing native ADD + RET
    }

    // spec: A64A-AMD64-18
    #[test]
    fn native_direct_relative_jump_declines_other_jump_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6789);
        let before = state.clone();
        for bytes in [
            &[0xff, 0x20][..],               // indirect [rax]
            &[0x66, 0xeb, 0],                // operand-size prefix
            &[0x40, 0xeb, 0],                // redundant REX
            &[0x40, 0xe9, 0, 0, 0, 0],       // prefixed direct rel32
            &[0x40, 0x72, 0],                // prefixed carry rel8
            &[0x66, 0x0f, 0x84, 0, 0, 0, 0], // prefixed conditional rel32
            &[0x40, 0x0f, 0x82, 0, 0, 0, 0], // prefixed carry rel32
            &[0x66, 0x0f, 0x83, 0, 0, 0, 0], // operand-size carry rel32
            &[0x40, 0x77, 0],                // prefixed JA rel8
            &[0x66, 0x76, 0],                // operand-size JBE rel8
            &[0x40, 0x0f, 0x87, 0, 0, 0, 0], // prefixed JA rel32
            &[0x66, 0x0f, 0x86, 0, 0, 0, 0], // operand-size JBE rel32
            &[0xeb],                         // incomplete low displacement
            &[0xe9, 0, 0, 0],                // incomplete wide displacement
            &[0x0f, 0x85, 0, 0, 0],          // incomplete wide displacement
            &[0x0f, 0x82, 0, 0, 0],          // incomplete carry rel32
            &[0x77],                         // incomplete JA rel8
            &[0x0f, 0x86, 0, 0, 0],          // incomplete JBE rel32
            &[0x40, 0x7c, 0],                // prefixed JL rel8
            &[0x66, 0x7d, 0],                // operand-size JGE rel8
            &[0x40, 0x0f, 0x8c, 0, 0, 0, 0], // prefixed JL rel32
            &[0x66, 0x0f, 0x8d, 0, 0, 0, 0], // operand-size JGE rel32
            &[0x7c],                         // incomplete JL rel8
            &[0x0f, 0x8d, 0, 0, 0],          // incomplete JGE rel32
            &[0x40, 0x7f, 0],                // prefixed JG rel8
            &[0x66, 0x7e, 0],                // operand-size JLE rel8
            &[0x40, 0x0f, 0x8f, 0, 0, 0, 0], // prefixed JG rel32
            &[0x66, 0x0f, 0x8e, 0, 0, 0, 0], // operand-size JLE rel32
            &[0x7f],                         // incomplete JG rel8
            &[0x0f, 0x8e, 0, 0, 0],          // incomplete JLE rel32
            &[0x40, 0x70, 0],                // prefixed JO rel8
            &[0x66, 0x78, 0],                // operand-size JS rel8
            &[0x40, 0x7a, 0],                // prefixed JP rel8
            &[0x40, 0x0f, 0x80, 0, 0, 0, 0], // prefixed JO rel32
            &[0x66, 0x0f, 0x88, 0, 0, 0, 0], // operand-size JS rel32
            &[0x70],                         // incomplete JO rel8
            &[0x0f, 0x8a, 0, 0, 0],          // incomplete JP rel32
        ] {
            assert!(!jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-13 A64A-AMD64-18
    #[test]
    fn native_rel32_jumps_match_scalar_state_and_taken_target_errors() {
        let mut jit = RegisterJit::new().unwrap();
        for (rip, displacement) in [
            (0x1_2345_1000, i32::MIN),
            (0x1_2345_1000, i32::MAX),
            (u64::MAX - 8, 0x4567),     // wraps to a canonical low address
            (0x7fff_ffff_fff7, 0x4567), // enters the noncanonical gap
        ] {
            for (prefix, invert) in [
                (&[0xe9][..], None),
                (&[0x0f, 0x84], Some(false)),
                (&[0x0f, 0x85], Some(true)),
            ] {
                let mut bytes = prefix.to_vec();
                bytes.extend_from_slice(&displacement.to_le_bytes());
                let next_rip = rip.wrapping_add(bytes.len() as u64);
                for zero in [false, true] {
                    let mut state = ScalarState::new(rip);
                    state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                    state.rflags = 0x893 | (u64::from(zero) << 6);
                    state.xmm[0] = [0x5a; 16];
                    state.mxcsr = 0x2041;
                    let mut scalar = state.clone();
                    let reference = scalar.step_scalar(&bytes);
                    let generated = jit.step(&mut state, &bytes);
                    match reference {
                        Ok(_) => {
                            assert!(generated.unwrap());
                            let delta = if invert.is_none_or(|invert| zero ^ invert) {
                                i64::from(displacement)
                            } else {
                                0
                            };
                            assert_eq!(state.rip, next_rip.wrapping_add_signed(delta));
                        }
                        Err(error) => {
                            assert_eq!(generated.unwrap_err(), format!("{error:?}"));
                            assert_eq!(state.rip, rip);
                        }
                    }
                    assert_eq!(state, scalar);
                }
            }
        }
        assert_eq!(jit.cache.used(), 8 + 12); // existing ADD and zero-condition leaves
    }

    // spec: A64A-AMD64-13
    #[test]
    fn native_carry_rel32_jumps_match_scalar_state_and_taken_target_errors() {
        let mut jit = RegisterJit::new().unwrap();
        let mut warm = ScalarState::new(0x1_2345_1000);
        assert!(jit.step(&mut warm, &[0x0f, 0x82, 0, 0, 0, 0]).unwrap());
        let published = jit.cache.used();
        assert!(published > 0);
        for (rip, displacement) in [
            (0x1_2345_1000, i32::MIN),
            (0x1_2345_1000, i32::MAX),
            (u64::MAX - 8, 0x4567),     // wraps to a canonical low address
            (0x7fff_ffff_fff7, 0x4567), // enters the noncanonical gap
        ] {
            for (prefix, invert) in [(&[0x0f, 0x82][..], false), (&[0x0f, 0x83], true)] {
                let mut bytes = prefix.to_vec();
                bytes.extend_from_slice(&displacement.to_le_bytes());
                let next_rip = rip.wrapping_add(bytes.len() as u64);
                for carry in [false, true] {
                    let mut state = ScalarState::new(rip);
                    state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                    state.rflags = 0x892 | u64::from(carry);
                    state.xmm[0] = [0x5a; 16];
                    state.mxcsr = 0x2041;
                    let taken = carry ^ invert;
                    let mut scalar = state.clone();
                    let reference = scalar.step_scalar(&bytes);
                    let generated = jit.step(&mut state, &bytes);
                    if rip == 0x7fff_ffff_fff7 {
                        if taken {
                            assert!(reference.is_err());
                            assert_eq!(state.rip, rip);
                        } else {
                            assert!(reference.is_ok());
                            assert_eq!(state.rip, next_rip);
                        }
                    }
                    match reference {
                        Ok(_) => {
                            assert!(generated.unwrap());
                            let delta = if taken { i64::from(displacement) } else { 0 };
                            assert_eq!(state.rip, next_rip.wrapping_add_signed(delta));
                        }
                        Err(error) => {
                            assert_eq!(generated.unwrap_err(), format!("{error:?}"));
                            assert_eq!(state.rip, rip);
                        }
                    }
                    assert_eq!(state, scalar);
                }
            }
        }
        assert_eq!(jit.cache.used(), published);
    }

    // spec: A64A-AMD64-13
    #[test]
    fn native_unsigned_above_jumps_match_scalar_state_and_taken_target_errors() {
        let mut jit = RegisterJit::new().unwrap();
        let mut warm = ScalarState::new(0x1_2345_1000);
        assert!(jit.step(&mut warm, &[0x77, 0]).unwrap());
        let published = jit.cache.used();
        assert!(published > 0);
        for (rip, opcode, displacement, noncanonical_target) in [
            (0x1_2345_1000, &[0x77][..], &[13][..], false),
            (0x1_2345_1000, &[0x76], &[0xef], false), // -17
            (0x1_2345_1000, &[0x0f, 0x87], &i32::MIN.to_le_bytes(), false),
            (0x1_2345_1000, &[0x0f, 0x86], &i32::MAX.to_le_bytes(), false),
            (u64::MAX - 8, &[0x0f, 0x87], &0x4567i32.to_le_bytes(), false),
            (0x7fff_ffff_fffb, &[0x77], &[4], true),
            (
                0x7fff_ffff_fff7,
                &[0x0f, 0x86],
                &0x4567i32.to_le_bytes(),
                true,
            ),
        ] {
            let mut bytes = opcode.to_vec();
            bytes.extend_from_slice(displacement);
            let next_rip = rip.wrapping_add(bytes.len() as u64);
            let invert = matches!(opcode, [0x76] | [0x0f, 0x86]);
            let delta = if displacement.len() == 1 {
                i64::from(displacement[0] as i8)
            } else {
                i64::from(i32::from_le_bytes(displacement.try_into().unwrap()))
            };
            for flags in [0, 1, 0x40, 0x41] {
                let mut state = ScalarState::new(rip);
                state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                state.rflags = (0x893 & !0x41) | flags;
                state.xmm[0] = [0x5a; 16];
                state.mxcsr = 0x2041;
                let above = flags & 0x41 == 0;
                let taken = above ^ invert;
                let expect_error = taken && noncanonical_target;
                let mut scalar = state.clone();
                let reference = scalar.step_scalar(&bytes);
                let generated = jit.step(&mut state, &bytes);
                assert_eq!(reference.is_err(), expect_error);
                assert_eq!(generated.is_err(), expect_error);
                if noncanonical_target {
                    if taken {
                        assert_eq!(state.rip, rip);
                    } else {
                        assert_eq!(state.rip, next_rip);
                    }
                }
                match reference {
                    Ok(_) => {
                        assert!(generated.unwrap());
                        let relative = if taken { delta } else { 0 };
                        assert_eq!(state.rip, next_rip.wrapping_add_signed(relative));
                    }
                    Err(error) => {
                        assert_eq!(generated.unwrap_err(), format!("{error:?}"));
                        assert_eq!(state.rip, rip);
                    }
                }
                assert_eq!(state, scalar);
            }
        }
        assert_eq!(jit.cache.used(), published);
    }

    // spec: A64A-AMD64-13
    #[test]
    fn native_signed_less_jumps_match_scalar_state_and_taken_target_errors() {
        let mut jit = RegisterJit::new().unwrap();
        let mut warm = ScalarState::new(0x1_2345_1000);
        assert!(jit.step(&mut warm, &[0x7c, 0]).unwrap());
        let published = jit.cache.used();
        assert!(published > 0);
        for (rip, opcode, displacement, noncanonical_target) in [
            (0x1_2345_1000, &[0x7c][..], &[13][..], false),
            (0x1_2345_1000, &[0x7d], &[0xef], false), // -17
            (0x1_2345_1000, &[0x0f, 0x8c], &i32::MIN.to_le_bytes(), false),
            (0x1_2345_1000, &[0x0f, 0x8d], &i32::MAX.to_le_bytes(), false),
            (u64::MAX - 8, &[0x0f, 0x8c], &0x4567i32.to_le_bytes(), false),
            (0x7fff_ffff_fffb, &[0x7c], &[4], true),
            (
                0x7fff_ffff_fff7,
                &[0x0f, 0x8d],
                &0x4567i32.to_le_bytes(),
                true,
            ),
        ] {
            let mut bytes = opcode.to_vec();
            bytes.extend_from_slice(displacement);
            let next_rip = rip.wrapping_add(bytes.len() as u64);
            let invert = matches!(opcode, [0x7d] | [0x0f, 0x8d]);
            let delta = if displacement.len() == 1 {
                i64::from(displacement[0] as i8)
            } else {
                i64::from(i32::from_le_bytes(displacement.try_into().unwrap()))
            };
            for flags in [0, 0x80, 0x800, 0x880, 0x41, 0xc1] {
                let mut state = ScalarState::new(rip);
                state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                state.rflags = (0x893 & !0x880) | flags;
                state.xmm[0] = [0x5a; 16];
                state.mxcsr = 0x2041;
                let less = (flags & 0x80 == 0) != (flags & 0x800 == 0);
                let taken = less ^ invert;
                let expect_error = taken && noncanonical_target;
                let mut scalar = state.clone();
                let reference = scalar.step_scalar(&bytes);
                let generated = jit.step(&mut state, &bytes);
                assert_eq!(reference.is_err(), expect_error);
                assert_eq!(generated.is_err(), expect_error);
                match reference {
                    Ok(_) => {
                        assert!(generated.unwrap());
                        let relative = if taken { delta } else { 0 };
                        assert_eq!(state.rip, next_rip.wrapping_add_signed(relative));
                    }
                    Err(error) => {
                        assert_eq!(generated.unwrap_err(), format!("{error:?}"));
                        assert_eq!(state.rip, rip);
                    }
                }
                assert_eq!(state, scalar);
            }
        }
        assert_eq!(jit.cache.used(), published);
    }

    // spec: A64A-AMD64-13
    #[test]
    fn native_signed_greater_jumps_match_scalar_state_and_taken_target_errors() {
        let mut jit = RegisterJit::new().unwrap();
        let mut warm = ScalarState::new(0x1_2345_1000);
        assert!(jit.step(&mut warm, &[0x7f, 0]).unwrap());
        let published = jit.cache.used();
        assert!(published > 0);
        for (rip, opcode, displacement, noncanonical_target) in [
            (0x1_2345_1000, &[0x7f][..], &[13][..], false),
            (0x1_2345_1000, &[0x7e], &[0xef], false), // -17
            (0x1_2345_1000, &[0x0f, 0x8f], &i32::MIN.to_le_bytes(), false),
            (0x1_2345_1000, &[0x0f, 0x8e], &i32::MAX.to_le_bytes(), false),
            (u64::MAX - 8, &[0x0f, 0x8f], &0x4567i32.to_le_bytes(), false),
            (0x7fff_ffff_fffb, &[0x7f], &[4], true),
            (
                0x7fff_ffff_fff7,
                &[0x0f, 0x8e],
                &0x4567i32.to_le_bytes(),
                true,
            ),
        ] {
            let mut bytes = opcode.to_vec();
            bytes.extend_from_slice(displacement);
            let next_rip = rip.wrapping_add(bytes.len() as u64);
            let invert = matches!(opcode, [0x7e] | [0x0f, 0x8e]);
            let delta = if displacement.len() == 1 {
                i64::from(displacement[0] as i8)
            } else {
                i64::from(i32::from_le_bytes(displacement.try_into().unwrap()))
            };
            for flags in [0, 0x40, 0x80, 0x800, 0xc0, 0x840, 0x880, 0x8c0, 0x01, 0x881] {
                let mut state = ScalarState::new(rip);
                state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                state.rflags = (0x893 & !0x8c1) | flags;
                state.xmm[0] = [0x5a; 16];
                state.mxcsr = 0x2041;
                let greater = flags & 0x40 == 0 && (flags & 0x80 == 0) == (flags & 0x800 == 0);
                let taken = greater ^ invert;
                let expect_error = taken && noncanonical_target;
                let mut scalar = state.clone();
                let reference = scalar.step_scalar(&bytes);
                let generated = jit.step(&mut state, &bytes);
                assert_eq!(reference.is_err(), expect_error);
                assert_eq!(generated.is_err(), expect_error);
                match reference {
                    Ok(_) => {
                        assert!(generated.unwrap());
                        let relative = if taken { delta } else { 0 };
                        assert_eq!(state.rip, next_rip.wrapping_add_signed(relative));
                    }
                    Err(error) => {
                        assert_eq!(generated.unwrap_err(), format!("{error:?}"));
                        assert_eq!(state.rip, rip);
                    }
                }
                assert_eq!(state, scalar);
            }
        }
        assert_eq!(jit.cache.used(), published);
    }

    // spec: A64A-AMD64-12 A64A-AMD64-13 A64A-AMD64-14
    #[test]
    fn native_conditions_match_scalar_for_jumps_sets_and_moves() {
        let mut jit = RegisterJit::new().unwrap();
        for nibble in 0..16u8 {
            for flags in 0..32u64 {
                let rflags = (flags & 1)
                    | ((flags & 2) << 1)
                    | ((flags & 4) << 4)
                    | ((flags & 8) << 4)
                    | ((flags & 16) << 7);
                for bytes in [
                    vec![0x70 + nibble, 13],
                    {
                        let mut wide = vec![0x0f, 0x80 + nibble];
                        wide.extend_from_slice(&(-17i32).to_le_bytes());
                        wide
                    },
                    vec![0x0f, 0x90 + nibble, 0xc0],
                    vec![0x48, 0x0f, 0x40 + nibble, 0xc1],
                ] {
                    let mut state = ScalarState::new(0x1_2345_1000);
                    state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                    if bytes.starts_with(&[0x48, 0x0f]) {
                        state.regs[0] = 0x1111_1111_1111_1111;
                        state.regs[1] = 0x2222_2222_2222_2200;
                    }
                    state.rflags = (0x893 & !0x8c5) | rflags;
                    state.xmm[0] = [0x5a; 16];
                    state.mxcsr = 0x2041;
                    let mut scalar = state.clone();
                    scalar.step_scalar(&bytes).unwrap();
                    assert!(jit.step(&mut state, &bytes).unwrap());
                    assert_eq!(state, scalar);
                }
            }
        }
        let mut state = ScalarState::new(0x7fff_ffff_fff7);
        state.rflags |= 4; // PF set, so JP is taken into the noncanonical gap
        let bytes = {
            let mut wide = vec![0x0f, 0x8a];
            wide.extend_from_slice(&0x4567i32.to_le_bytes());
            wide
        };
        let mut scalar = state.clone();
        let error = scalar.step_scalar(&bytes).unwrap_err();
        assert_eq!(
            jit.step(&mut state, &bytes).unwrap_err(),
            format!("{error:?}")
        );
        assert_eq!(state.rip, 0x7fff_ffff_fff7);
    }

    // spec: A64A-AMD64-13 A64A-AMD64-18
    #[test]
    fn native_relative_jumps_leave_the_target_to_the_existing_next_fetch() {
        use adv_cpu_core::amd64::{GuestAddressSpace, MemoryError, PAGE_SIZE, Permissions};

        let mut memory = GuestAddressSpace::new(1);
        memory
            .map_zeroed(
                0x1000,
                PAGE_SIZE as u64,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        memory.write(0x1ffc, &[0x74, 3, 0xeb, 1]).unwrap();
        memory.write(0x1fd0, &[0x72, 0x2f]).unwrap();
        memory.write(0x1fe0, &[0xe9, 0x1c, 0, 0, 0]).unwrap();
        memory.write(0x1fe5, &[0x0f, 0x84, 0x16, 0, 0, 0]).unwrap();
        memory
            .protect(
                0x1000,
                PAGE_SIZE as u64,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        for rip in [0x1ffc, 0x1ffe, 0x1fe0, 0x1fe5, 0x1fd0] {
            let mut state = ScalarState::new(rip);
            state.rflags |= 0x41;
            let mut reference = state.clone();
            reference.step(&mut memory).unwrap();
            let mut jit = RegisterJit::new().unwrap();
            assert!(
                memory
                    .with_executable_bytes(state.rip, |bytes| jit.step(&mut state, bytes))
                    .unwrap()
                    .unwrap()
            );
            assert_eq!(state, reference);
            assert_eq!(state.rip, 0x2001);
            assert_eq!(
                memory.with_executable_bytes(state.rip, |_| ()),
                Err(MemoryError::Unmapped(0x2001))
            );
        }
    }

    // spec: A64A-AMD64-14
    #[test]
    fn native_conditional_moves_preserve_full_false_values_and_flags() {
        let mut jit = RegisterJit::new().unwrap();
        for (dst, src, invert, bytes) in [
            (0, 1, false, [0x48, 0x0f, 0x44, 0xc1]), // cmove rax, rcx
            (9, 10, true, [0x4d, 0x0f, 0x45, 0xca]), // cmovne r9, r10
            (9, 9, false, [0x4d, 0x0f, 0x44, 0xc9]), // cmove r9, r9
            (0, 0, true, [0x48, 0x0f, 0x45, 0xc0]),  // cmovne rax, rax
        ] {
            for zero in [false, true] {
                let mut state = ScalarState::new(0x1_2345_0000);
                state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dea0 + i as u64);
                state.regs[src] = 0xfedc_ba98_7654_3210;
                state.rflags = 0x893 | (u64::from(zero) << 6);
                state.xmm[0] = [0x5a; 16];
                let expected = state.regs[if zero ^ invert { src } else { dst }];
                let mut reference = state.clone();
                reference.step_scalar(&bytes).unwrap();
                assert!(jit.step(&mut state, &bytes).unwrap());
                assert_eq!(state, reference);
                assert_eq!(state.regs[dst], expected);
            }
        }
        assert_eq!(jit.cache.used(), 6 * 4);
    }

    // spec: A64A-AMD64-19
    #[test]
    fn native_add32_uses_full_low_width_flags_and_zero_extends() {
        let mut jit = RegisterJit::new().unwrap();
        let values = [
            (0, 0),
            (u32::MAX, 1),
            (0x7fff_ffff, 1),
            (0x8000_0000, u32::MAX),
            (0x8000_0000, 0x8000_0000),
            (0xf, 1),
            (0x200, 1),
            (0x200, 3),
        ];
        for (dst, source, bytes) in [
            (0, 1, &[0x01, 0xc8][..]),    // add eax, ecx
            (9, 2, &[0x41, 0x01, 0xd1]),  // add r9d, edx
            (3, 10, &[0x44, 0x01, 0xd3]), // add ebx, r10d
            (9, 10, &[0x45, 0x01, 0xd1]), // add r9d, r10d
            (0, 0, &[0x01, 0xc0]),        // add eax, eax
        ] {
            for (lhs, rhs) in values {
                let mut state = ScalarState::new(0x1_2345_6000);
                state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dd00 + i as u64);
                state.regs[dst] = 0xfedc_ba98_0000_0000 | u64::from(lhs);
                state.regs[source] = 0x9876_5432_0000_0000 | u64::from(rhs);
                state.rflags = 0xed7;
                state.xmm[0] = [0x5a; 16];
                let want = (state.regs[dst] as u32).wrapping_add(state.regs[source] as u32);
                let mut scalar = state.clone();
                scalar.step_scalar(bytes).unwrap();
                assert!(jit.step(&mut state, bytes).unwrap());
                assert_eq!(state.regs[dst], u64::from(want));
                assert_eq!(state, scalar);
            }
        }
        let entry = jit.add32_entry.unwrap();
        assert_eq!(
            jit.cache.word(entry),
            encode::add(
                Size::W,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                Shift::Lsl,
                0
            )
        );
        assert_eq!(jit.cache.used(), 8);
    }

    // spec: A64A-AMD64-19
    #[test]
    fn native_add32_declines_other_widths_and_operand_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0x1234_5678_9abc_def0;
        let before = state.clone();
        for bytes in [
            &[0x00, 0xe0][..],         // add al, ah
            &[0xf0, 0x66, 0x01, 0xc8], // locked add [rax], cx
            &[0xf0, 0x01, 0x08],       // locked add [rax], ecx
            &[0x01, 0xe0],             // add eax, esp
            &[0x01, 0xc4],             // add esp, eax
            &[0x03, 0xc1],             // alternate add eax, ecx
            &[0x40, 0x01, 0xc8],       // empty REX
            &[0x42, 0x01, 0xc8],       // redundant REX.X
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-20
    #[test]
    fn native_sub32_and_cmp32_share_width_flags_with_distinct_writeback() {
        let mut jit = RegisterJit::new().unwrap();
        let pairs: [(u32, u32); 8] = [
            (0, 1),
            (0x8000_0000, 1),
            (0x7fff_ffff, u32::MAX),
            (0x8000_0000, 0x8000_0000),
            (0x0123_4567, 0x0123_4567),
            (0x10, 1),
            (0x200, 1),
            (0x200, 3),
        ];
        for opcode in [0x29, 0x39] {
            for (dst, src, rex, modrm) in [
                (0, 1, 0, 0xc8),
                (9, 2, 0x41, 0xd1),
                (3, 10, 0x44, 0xd3),
                (9, 10, 0x45, 0xd1),
                (0, 0, 0, 0xc0),
            ] {
                let bytes = [rex, opcode, modrm];
                let code = &bytes[usize::from(rex == 0)..];
                for (lhs, rhs) in pairs {
                    let mut state = ScalarState::new(0x1_2345_6000);
                    state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dd00 + i as u64);
                    state.regs[dst] = 0xfedc_ba98_0000_0000 | u64::from(lhs);
                    state.regs[src] = 0x9876_5432_0000_0000 | u64::from(rhs);
                    state.rflags = 0xed7;
                    state.xmm[0] = [0x5a; 16];
                    let old = state.regs[dst];
                    let difference = (old as u32).wrapping_sub(state.regs[src] as u32);
                    let mut scalar = state.clone();
                    scalar.step_scalar(code).unwrap();
                    assert!(jit.step(&mut state, code).unwrap());
                    assert_eq!(state, scalar);
                    assert_eq!(
                        state.regs[dst],
                        if opcode == 0x39 {
                            old
                        } else {
                            u64::from(difference)
                        }
                    );
                }
            }
        }
        let entry = jit.sub32_entry.unwrap();
        assert_eq!(
            jit.cache.word(entry),
            encode::sub(
                Size::W,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                Shift::Lsl,
                0
            )
        );
        assert_eq!(jit.cache.used(), 8);
    }

    // spec: A64A-AMD64-20
    #[test]
    fn native_sub32_and_cmp32_decline_unadmitted_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0xfedc_ba98_7654_3210;
        let before = state.clone();
        for bytes in [
            &[0xf0, 0x29, 0x08][..],   // locked sub [rax], ecx
            &[0xf0, 0x39, 0x08],       // locked cmp [rax], ecx
            &[0x29, 0xe0],             // sub eax, esp
            &[0x39, 0xc4],             // cmp esp, eax
            &[0x2b, 0xc1],             // alternate sub eax, ecx
            &[0x3b, 0xc1],             // alternate cmp eax, ecx
            &[0xf0, 0x66, 0x29, 0xc8], // locked sub [rax], cx
            &[0x40, 0x39, 0xc8],       // redundant REX on cmp eax, ecx
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-17
    #[test]
    fn native_test_and_xor_match_scalar_flags_and_writeback() {
        let mut jit = RegisterJit::new().unwrap();
        let inputs = [
            (0, 0),
            (0x8000_0000_0000_0003, u64::MAX),
            (0x8000_0000_0000_0000, 0x8000_0000_0000_0000),
            (0x8000_0000_0000_0000, 0x4000_0000_0000_0000),
            (0x0000_0001_0000_0002, 0x0000_0001_0000_0003),
            (0x1234_5678_9abc_de00, 0x1234_5678_9abc_de01),
        ];
        for opcode in [0x85, 0x31] {
            for (dst, src, rex, modrm) in
                [(0, 1, 0x48, 0xc8), (9, 10, 0x4d, 0xd1), (0, 0, 0x48, 0xc0)]
            {
                let bytes = [rex, opcode, modrm];
                for (lhs, rhs) in inputs {
                    for previous in [0x0e83, 0x0ed7] {
                        let mut state = ScalarState::new(0x1_2345_6000);
                        state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dd00 + i as u64);
                        state.regs[dst] = lhs;
                        state.regs[src] = rhs;
                        let old_dst = state.regs[dst];
                        state.rflags = previous;
                        state.xmm[0] = [0x5a; 16];
                        let mut scalar = state.clone();
                        scalar.step_scalar(&bytes).unwrap();
                        assert!(jit.step(&mut state, &bytes).unwrap());
                        assert_eq!(state, scalar);
                        assert_eq!(state.rflags & 0x10, previous & 0x10);
                        if opcode == 0x85 {
                            assert_eq!(state.regs[dst], old_dst);
                        } else if dst == src {
                            assert_eq!(state.regs[dst], 0);
                        }
                    }
                }
            }
        }
        assert_eq!(jit.cache.used(), 16); // two generated operation+RET leaves
    }

    // spec: A64A-AMD64-17
    #[test]
    fn native_logic_declines_unadmitted_widths_memory_and_stack_registers() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0x8123_4567_89ab_cdef;
        state.rflags = 0x8d7;
        let before = state.clone();
        for bytes in [
            &[0xf0, 0x48, 0x85, 0x01][..], // locked test [rcx], rax
            &[0xf0, 0x48, 0x31, 0x01],     // locked xor [rcx], rax
            &[0x84, 0xe0],                 // test al, ah
            &[0x30, 0xe0],                 // xor al, ah
            &[0x48, 0x85, 0xe0],           // test rax, rsp
            &[0x48, 0x31, 0xc4],           // xor rsp, rax
            &[0x48, 0x33, 0xc1],           // alternate encoding xor rax, rcx
            &[0x4a, 0x85, 0xc8],           // redundant REX.X
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-26
    #[test]
    fn native_and_and_or_use_full_width_flags_and_writeback() {
        let mut jit = RegisterJit::new().unwrap();
        let mut test_state = ScalarState::new(0x1_2345_6000);
        assert!(jit.step(&mut test_state, &[0x48, 0x85, 0xc8]).unwrap());
        let and_leaf = jit.logic_entries[RegisterLogic::Test.leaf_slot()].unwrap();
        let inputs = [
            (0, 0),
            (0x8000_0000_0000_0003, u64::MAX),
            (0x8000_0000_0000_0000, 0x4000_0000_0000_0000),
            (0x0000_0001_0000_0002, 0x0000_0001_0000_0003),
            (0x1234_5678_9abc_de00, 0x1234_5678_9abc_de01),
            (0x1234_5679_7654_3210, 0x0000_0001_ffff_ffff),
            (0x1234_0000_0000_0021, 0x0000_5678_0000_0010),
        ];
        for opcode in [0x21, 0x09] {
            for (dst, src, rex, modrm) in [
                (0, 1, 0x48, 0xc8),
                (9, 2, 0x49, 0xd1),
                (3, 10, 0x4c, 0xd3),
                (9, 10, 0x4d, 0xd1),
                (0, 0, 0x48, 0xc0),
            ] {
                let bytes = [rex, opcode, modrm];
                for (lhs, rhs) in inputs {
                    for flags in [0xe83, 0xed7] {
                        let mut state = ScalarState::new(0x1_2345_6000);
                        state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dd00 + i as u64);
                        state.regs[dst] = lhs;
                        state.regs[src] = rhs;
                        state.rflags = flags;
                        state.xmm[0] = [0x5a; 16];
                        let dst_value = state.regs[dst];
                        let want = if opcode == 0x21 {
                            dst_value & rhs
                        } else {
                            dst_value | rhs
                        };
                        let mut scalar = state.clone();
                        scalar.step_scalar(&bytes).unwrap();
                        assert!(jit.step(&mut state, &bytes).unwrap());
                        assert_eq!(state, scalar);
                        assert_eq!(state.rflags & 0x10, flags & 0x10);
                        assert_eq!(state.regs[dst], want);
                    }
                }
            }
        }
        assert_eq!(jit.logic_entry(RegisterLogic::And).unwrap(), and_leaf);
        let x0 = Reg::new(0);
        let x1 = Reg::new(1);
        assert_eq!(
            jit.cache.word(and_leaf),
            encode::and(Size::X, x0, x0, x1, Shift::Lsl, 0)
        );
        assert_eq!(
            jit.cache
                .word(jit.logic_entries[RegisterLogic::Or.leaf_slot()].unwrap()),
            encode::orr(Size::X, x0, x0, x1, Shift::Lsl, 0)
        );
        assert_eq!(jit.cache.used(), 16);
    }

    // spec: A64A-AMD64-26
    #[test]
    fn native_and_and_or_decline_unadmitted_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0xfedc_ba98_7654_3210;
        let before = state.clone();
        for bytes in [
            &[0xf0, 0x48, 0x21, 0x08][..], // locked and [rax], rcx
            &[0xf0, 0x48, 0x09, 0x08],     // locked or [rax], rcx
            &[0x48, 0x21, 0xe0],           // and rax, rsp
            &[0x48, 0x09, 0xc4],           // or rsp, rax
            &[0x48, 0x23, 0xc1],           // alternate and rax, rcx
            &[0x48, 0x0b, 0xc1],           // alternate or rax, rcx
            &[0x4a, 0x21, 0xc8],           // redundant REX.X
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-23
    #[test]
    fn native_and_and_or32_use_low_width_flags_and_keep_undefined_af() {
        let mut jit = RegisterJit::new().unwrap();
        let mut test_state = ScalarState::new(0x1_2345_6000);
        assert!(jit.step(&mut test_state, &[0x85, 0xc8]).unwrap());
        let and_leaf = jit.logic_entries[RegisterLogic::Test32.leaf_slot()].unwrap();
        let pairs: [(u32, u32); 7] = [
            (0, 0),
            (0x8000_0000, 0x8000_0000),
            (0x8000_0000, 0x4000_0000),
            (0x8000_0003, u32::MAX),
            (0x100, 0x200),
            (0x1234_5678, 0x1234_5679),
            (3, 1),
        ];
        for opcode in [0x21, 0x09] {
            for (dst, src, rex, modrm) in [
                (0, 1, 0, 0xc8),
                (9, 2, 0x41, 0xd1),
                (3, 10, 0x44, 0xd3),
                (9, 10, 0x45, 0xd1),
                (0, 0, 0, 0xc0),
                (12, 1, 0x41, 0xcc),
                (0, 12, 0x44, 0xe0),
                (12, 12, 0x45, 0xe4),
            ] {
                let bytes = [rex, opcode, modrm];
                let code = &bytes[usize::from(rex == 0)..];
                for (lhs, rhs) in pairs {
                    for flags in [0xe83, 0xed7] {
                        let mut state = ScalarState::new(0x1_2345_6000);
                        state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dd00 + i as u64);
                        state.regs[dst] = 0xfedc_ba98_0000_0000 | u64::from(lhs);
                        state.regs[src] = 0x9876_5432_0000_0000 | u64::from(rhs);
                        state.rflags = flags;
                        state.xmm[0] = [0x5a; 16];
                        let want = if opcode == 0x21 {
                            u64::from((state.regs[dst] as u32) & (state.regs[src] as u32))
                        } else {
                            u64::from((state.regs[dst] as u32) | (state.regs[src] as u32))
                        };
                        let mut scalar = state.clone();
                        scalar.step_scalar(code).unwrap();
                        assert!(jit.step(&mut state, code).unwrap());
                        assert_eq!(state, scalar);
                        assert_eq!(state.rflags & 0x10, flags & 0x10);
                        assert_eq!(state.regs[dst], want);
                    }
                }
            }
        }
        let x0 = Reg::new(0);
        let x1 = Reg::new(1);
        assert_eq!(jit.logic_entry(RegisterLogic::And32).unwrap(), and_leaf);
        assert_eq!(
            jit.cache.word(and_leaf),
            encode::and(Size::W, x0, x0, x1, Shift::Lsl, 0)
        );
        assert_eq!(
            jit.cache
                .word(jit.logic_entries[RegisterLogic::Or32.leaf_slot()].unwrap()),
            encode::orr(Size::W, x0, x0, x1, Shift::Lsl, 0)
        );
        assert_eq!(jit.cache.used(), 16);
    }

    // spec: A64A-AMD64-23
    #[test]
    fn native_and_and_or32_decline_unadmitted_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0xfedc_ba98_7654_3210;
        let before = state.clone();
        for bytes in [
            &[0xf0, 0x21, 0x08][..],   // locked and [rax], ecx
            &[0xf0, 0x09, 0x08],       // locked or [rax], ecx
            &[0x21, 0xe0],             // and eax, esp
            &[0x09, 0xc4],             // or esp, eax
            &[0x23, 0xc1],             // alternate and eax, ecx
            &[0x0b, 0xc1],             // alternate or eax, ecx
            &[0xf0, 0x66, 0x21, 0xc8], // locked and [rax], cx
            &[0x40, 0x21, 0xc8],       // redundant REX on and eax, ecx
            &[0x42, 0x21, 0xc8],       // redundant REX.X on and eax, ecx
            &[0xf0, 0x66, 0x09, 0xc8], // locked or [rax], cx
            &[0x40, 0x09, 0xc8],       // redundant REX on or eax, ecx
            &[0x42, 0x09, 0xc8],       // redundant REX.X on or eax, ecx
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-23
    #[test]
    fn native_test_and_xor32_use_low_width_flags_and_keep_undefined_af() {
        let mut jit = RegisterJit::new().unwrap();
        let pairs: [(u32, u32); 7] = [
            (0, 0),
            (0x8000_0000, 0x8000_0000),
            (0x8000_0000, 0x4000_0000),
            (0x8000_0003, u32::MAX),
            (0x100, 0x200),
            (0x1234_5678, 0x1234_5679),
            (3, 1),
        ];
        for opcode in [0x85, 0x31] {
            for (dst, src, rex, modrm) in [
                (0, 1, 0, 0xc8),
                (9, 2, 0x41, 0xd1),
                (3, 10, 0x44, 0xd3),
                (9, 10, 0x45, 0xd1),
                (0, 0, 0, 0xc0),
            ] {
                let bytes = [rex, opcode, modrm];
                let code = &bytes[usize::from(rex == 0)..];
                for (lhs, rhs) in pairs {
                    for flags in [0xe83, 0xed7] {
                        let mut state = ScalarState::new(0x1_2345_6000);
                        state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_dd00 + i as u64);
                        state.regs[dst] = 0xfedc_ba98_0000_0000 | u64::from(lhs);
                        state.regs[src] = 0x9876_5432_0000_0000 | u64::from(rhs);
                        state.rflags = flags;
                        state.xmm[0] = [0x5a; 16];
                        let old = state.regs[dst];
                        let xor = (old as u32) ^ (state.regs[src] as u32);
                        let mut scalar = state.clone();
                        scalar.step_scalar(code).unwrap();
                        assert!(jit.step(&mut state, code).unwrap());
                        assert_eq!(state, scalar);
                        assert_eq!(state.rflags & 0x10, flags & 0x10);
                        assert_eq!(
                            state.regs[dst],
                            if opcode == 0x85 { old } else { u64::from(xor) }
                        );
                    }
                }
            }
        }
        let x0 = Reg::new(0);
        let x1 = Reg::new(1);
        assert_eq!(
            jit.cache
                .word(jit.logic_entries[RegisterLogic::Test32.leaf_slot()].unwrap()),
            encode::and(Size::W, x0, x0, x1, Shift::Lsl, 0)
        );
        assert_eq!(
            jit.cache
                .word(jit.logic_entries[RegisterLogic::Xor32.leaf_slot()].unwrap()),
            encode::eor(Size::W, x0, x0, x1, Shift::Lsl, 0)
        );
        assert_eq!(jit.cache.used(), 16);
    }

    // spec: A64A-AMD64-23
    #[test]
    fn native_test_and_xor32_decline_unadmitted_operand_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0xfedc_ba98_7654_3210;
        let before = state.clone();
        for bytes in [
            &[0xf0, 0x85, 0x08][..],   // locked test [rax], ecx
            &[0xf0, 0x31, 0x08],       // locked xor [rax], ecx
            &[0x85, 0xe0],             // test eax, esp
            &[0x31, 0xc4],             // xor esp, eax
            &[0x33, 0xc1],             // alternate xor eax, ecx
            &[0xf0, 0x66, 0x85, 0xc8], // locked test [rax], cx
            &[0x40, 0x31, 0xc8],       // redundant REX on xor eax, ecx
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-16
    #[test]
    fn native_movss_merges_exact_low_bits_and_preserves_the_rest_of_the_guest() {
        let mut jit = RegisterJit::new().unwrap();
        for (dst, source, bytes) in [
            (0, 1, &[0xf3, 0x0f, 0x10, 0xc1][..]),     // xmm0, xmm1
            (4, 12, &[0xf3, 0x41, 0x0f, 0x10, 0xe4]),  // xmm4, xmm12
            (9, 2, &[0xf3, 0x44, 0x0f, 0x10, 0xca]),   // xmm9, xmm2
            (9, 10, &[0xf3, 0x45, 0x0f, 0x10, 0xca]),  // xmm9, xmm10
            (15, 15, &[0xf3, 0x45, 0x0f, 0x10, 0xff]), // xmm15, xmm15
        ] {
            for low in [0x8000_0000_u32, 0x7f80_1234, 0x0123_4567, 0xffff_ffff] {
                let mut state = ScalarState::new(0x1_2345_6000);
                state.xmm =
                    std::array::from_fn(|xmm| std::array::from_fn(|byte| (xmm * 16 + byte) as u8));
                state.xmm[source][..4].copy_from_slice(&low.to_le_bytes());
                state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64);
                state.gs_base = 0x1_4321_0000;
                state.rflags = 0x8d7;
                state.mxcsr = 0x2041;
                let mut want_xmm = state.xmm[dst];
                want_xmm[..4].copy_from_slice(&low.to_le_bytes());
                let mut scalar = state.clone();
                scalar.step_scalar(bytes).unwrap();
                assert!(jit.step(&mut state, bytes).unwrap());
                assert_eq!(state.xmm[dst], want_xmm);
                assert_eq!(state, scalar);
            }
        }
        assert_eq!(jit.cache.used(), 8); // one generated BFI + RET leaf
    }

    // spec: A64A-AMD64-16
    #[test]
    fn native_movss_declines_other_moves_and_encodings_without_mutation() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.xmm[0] = [0x42; 16];
        state.xmm[1] = [0xc7; 16];
        let before = state.clone();
        for bytes in [
            &[0xf3, 0x0f, 0x10, 0x01][..],   // memory source
            &[0xf3, 0x0f, 0x11, 0x01],       // memory destination
            &[0xf3, 0x0f, 0x11, 0xc1],       // alternate register encoding
            &[0xf2, 0x0f, 0x10, 0xc1],       // MOVSD
            &[0xc5, 0xfa, 0x10, 0xc1],       // VEX VMOVSS
            &[0x65, 0xf3, 0x0f, 0x10, 0xc1], // segment prefix
            &[0xf3, 0x42, 0x0f, 0x10, 0xc1], // redundant REX.X
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-22
    #[test]
    fn native_packed_logic_matches_full_xmm_and_scalar_state_for_all_register_pairs() {
        let mut jit = RegisterJit::new().unwrap();
        for dst in 0..16 {
            for source in 0..16 {
                let rex = ((dst >> 3) << 2) | (source >> 3);
                let modrm = 0xc0 | (((dst & 7) << 3) | (source & 7)) as u8;
                for (prefixed, opcode, operation) in [
                    (true, 0xef, PackedLogic::Xor),
                    (false, 0x57, PackedLogic::Xor),
                    (true, 0x57, PackedLogic::Xor),
                    (true, 0xdb, PackedLogic::And),
                    (false, 0x54, PackedLogic::And),
                    (true, 0x54, PackedLogic::And),
                    (true, 0xeb, PackedLogic::Or),
                    (false, 0x56, PackedLogic::Or),
                    (true, 0x56, PackedLogic::Or),
                    (true, 0xdf, PackedLogic::AndNot),
                    (false, 0x55, PackedLogic::AndNot),
                    (true, 0x55, PackedLogic::AndNot),
                ] {
                    let extended = [0x66, 0x40 | rex as u8, 0x0f, opcode, modrm];
                    let unextended = [0x66, 0x0f, opcode, modrm];
                    let bytes = if rex == 0 {
                        &unextended[..]
                    } else {
                        &extended[..]
                    };
                    let bytes = if prefixed { bytes } else { &bytes[1..] };
                    for seed in [0_u8, 75, 255] {
                        let mut state = ScalarState::new(0x1_2345_6000);
                        state.xmm = std::array::from_fn(|reg| {
                            std::array::from_fn(|i| {
                                (reg as u8)
                                    .wrapping_mul(23)
                                    .wrapping_add((i as u8).wrapping_mul(17))
                                    .wrapping_add(seed)
                            })
                        });
                        state.mxcsr = 0x1f80 | u32::from(seed & 0x3f);
                        state.rflags = 0x202 | u64::from(seed);
                        state.gs_base = 0x1_4321_0000;
                        state.regs = std::array::from_fn(|i| 0x1234_5678_0000_0040 + i as u64);
                        let mut expected = state.clone();
                        expected.xmm[dst] = std::array::from_fn(|i| match operation {
                            PackedLogic::Xor => state.xmm[dst][i] ^ state.xmm[source][i],
                            PackedLogic::And => state.xmm[dst][i] & state.xmm[source][i],
                            PackedLogic::Or => state.xmm[dst][i] | state.xmm[source][i],
                            PackedLogic::AndNot => state.xmm[source][i] & !state.xmm[dst][i],
                        });
                        expected.rip += bytes.len() as u64;
                        let mut reference = state.clone();
                        reference.step_scalar(bytes).unwrap();
                        assert!(jit.step(&mut state, bytes).unwrap());
                        assert_eq!(state, expected);
                        assert_eq!(state, reference);
                    }
                }
            }
        }
        let address = jit.logic_entries[RegisterLogic::Xor.leaf_slot()].unwrap();
        assert_eq!(
            jit.cache.word(address),
            encode::eor(
                Size::X,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                Shift::Lsl,
                0
            )
        );
        let and_leaf = jit.logic_entries[RegisterLogic::Test.leaf_slot()].unwrap();
        assert_eq!(jit.logic_entry(RegisterLogic::And).unwrap(), and_leaf);
        assert_eq!(
            jit.cache.word(and_leaf),
            encode::and(
                Size::X,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                Shift::Lsl,
                0
            )
        );
        let or_leaf = jit.logic_entries[RegisterLogic::Or.leaf_slot()].unwrap();
        assert_eq!(jit.logic_entry(RegisterLogic::Or).unwrap(), or_leaf);
        assert_eq!(
            jit.cache.word(or_leaf),
            encode::orr(
                Size::X,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                Shift::Lsl,
                0
            )
        );
        assert_eq!(
            jit.cache.word(jit.packed_and_not_entry.unwrap()),
            encode::bic(
                Size::X,
                Reg::new(0),
                Reg::new(1),
                Reg::new(0),
                Shift::Lsl,
                0
            )
        );
        assert_eq!(jit.cache.used(), 32); // one EOR, AND, ORR and BIC leaf each
    }

    // spec: A64A-AMD64-22
    #[test]
    fn native_packed_logic_declines_noncanonical_forms_without_mutation() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_6000);
        state.xmm[0] = [0x46; 16];
        state.xmm[1] = [0xf2; 16];
        state.rflags = 0x8d7;
        state.mxcsr = 0x2041;
        let before = state.clone();
        for bytes in [
            &[0x66, 0x0f, 0xef, 0x01][..],   // memory source
            &[0x0f, 0xef, 0xc1],             // MMX PXOR
            &[0xc5, 0xf1, 0xef, 0xc2],       // VEX VPXOR
            &[0x0f, 0x57, 0x01],             // XORPS memory source
            &[0x66, 0x0f, 0x57, 0x01],       // XORPD memory source
            &[0xc5, 0xf0, 0x57, 0xc2],       // VEX VXORPS
            &[0xc5, 0xf1, 0x57, 0xc2],       // VEX VXORPD
            &[0xf3, 0x0f, 0x57, 0xc1],       // unsupported prefix
            &[0x40, 0x0f, 0x57, 0xc1],       // redundant REX on XORPS
            &[0x66, 0x42, 0x0f, 0x57, 0xc1], // redundant REX.X on XORPD
            &[0x66, 0x40, 0x0f, 0xef, 0xc1], // redundant REX
            &[0x66, 0x42, 0x0f, 0xef, 0xc1], // redundant REX.X
            &[0x66, 0x48, 0x0f, 0xef, 0xc1], // unnecessary REX.W
            &[0x65, 0x66, 0x0f, 0xef, 0xc1], // segment prefix
            &[0x66, 0x0f, 0xef],             // truncated
            &[0x66, 0x0f, 0xdb, 0x01],       // PAND memory source
            &[0x0f, 0xdb, 0xc1],             // MMX PAND
            &[0x0f, 0x54, 0x01],             // ANDPS memory source
            &[0x66, 0x0f, 0x54, 0x01],       // ANDPD memory source
            &[0xc5, 0xf1, 0xdb, 0xc2],       // VEX VPAND
            &[0xc5, 0xf0, 0x54, 0xc2],       // VEX VANDPS
            &[0xc5, 0xf1, 0x54, 0xc2],       // VEX VANDPD
            // EVEX VANDPS
            &[0x62, 0xf1, 0x74, 0x08, 0x54, 0xc2],
            &[0xf3, 0x0f, 0x54, 0xc1],       // unsupported prefix
            &[0x40, 0x0f, 0x54, 0xc1],       // redundant REX on ANDPS
            &[0x66, 0x42, 0x0f, 0x54, 0xc1], // redundant REX.X on ANDPD
            &[0x66, 0x48, 0x0f, 0xdb, 0xc1], // unnecessary REX.W on PAND
            &[0x65, 0x66, 0x0f, 0xdb, 0xc1], // segment prefix
            &[0x66, 0x0f, 0xdb],             // truncated
            &[0x66, 0x0f, 0xeb, 0x01],       // POR memory source
            &[0x0f, 0xeb, 0xc1],             // MMX POR
            &[0x0f, 0x56, 0x01],             // ORPS memory source
            &[0x66, 0x0f, 0x56, 0x01],       // ORPD memory source
            &[0xc5, 0xf1, 0xeb, 0xc2],       // VEX VPOR
            &[0xc5, 0xf0, 0x56, 0xc2],       // VEX VORPS
            &[0xc5, 0xf1, 0x56, 0xc2],       // VEX VORPD
            // EVEX VORPS
            &[0x62, 0xf1, 0x74, 0x08, 0x56, 0xc2],
            &[0x40, 0x0f, 0x56, 0xc1],       // redundant REX on ORPS
            &[0x66, 0x42, 0x0f, 0x56, 0xc1], // redundant REX.X on ORPD
            &[0x66, 0x48, 0x0f, 0xeb, 0xc1], // unnecessary REX.W on POR
            &[0x65, 0x66, 0x0f, 0xeb, 0xc1], // segment prefix
            &[0x66, 0x0f, 0xeb],             // truncated
            &[0x66, 0x0f, 0xdf, 0x01],       // PANDN memory source
            &[0x0f, 0xdf, 0xc1],             // MMX PANDN
            &[0x0f, 0x55, 0x01],             // ANDNPS memory source
            &[0x66, 0x0f, 0x55, 0x01],       // ANDNPD memory source
            &[0xc5, 0xf1, 0xdf, 0xc2],       // VEX VPANDN
            &[0xc5, 0xf0, 0x55, 0xc2],       // VEX VANDNPS
            &[0xc5, 0xf1, 0x55, 0xc2],       // VEX VANDNPD
            // EVEX VANDNPS
            &[0x62, 0xf1, 0x74, 0x08, 0x55, 0xc2],
            &[0xf3, 0x0f, 0x55, 0xc1],       // unsupported prefix
            &[0x40, 0x0f, 0x55, 0xc1],       // redundant REX on ANDNPS
            &[0x66, 0x42, 0x0f, 0x55, 0xc1], // redundant REX.X on ANDNPD
            &[0x66, 0x48, 0x0f, 0xdf, 0xc1], // unnecessary REX.W on PANDN
            &[0x65, 0x66, 0x0f, 0xdf, 0xc1], // segment prefix
            &[0x66, 0x0f, 0xdf],             // truncated
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-15
    #[test]
    fn native_read_address_matches_scalar_state_and_checked_read_errors() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions, ScalarStepError};

        let page = PAGE_SIZE as u64;
        let code = 0x1000;
        let data = 0x1_1234_5000;
        let address = data + page - 3; // an ordinary unaligned qword across two pages
        let value = 0xfedc_ba98_7654_3210_u64;
        let writable = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut jit = RegisterJit::new().unwrap();

        for (base, index, bytes) in [
            (address + 8, 0, [0x48, 0x8b, 0x40, 0xf8]), // mov rax, [rax - 8]
            (address - 16, 9, [0x4d, 0x8b, 0x51, 0x10]), // mov r10, [r9 + 16]
        ] {
            let mut memory = GuestAddressSpace::new(3);
            memory.map_zeroed(code, page, writable).unwrap();
            memory.map_zeroed(data, page * 2, writable).unwrap();
            memory.write(code, &bytes).unwrap();
            memory.write(address, &value.to_le_bytes()).unwrap();
            memory
                .protect(
                    code,
                    page,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();

            let mut initial = ScalarState::new(code);
            initial.regs = std::array::from_fn(|i| 0x1234_5678_0123_0000 + i as u64);
            initial.regs[index] = base;
            initial.rflags = 0x893;
            initial.xmm[0] = [0x5a; 16];
            assert!(!jit.step(&mut initial, &bytes).unwrap());

            for access in [Some(true), Some(false), None] {
                if let Some(readable) = access {
                    memory
                        .protect(
                            data + page,
                            page,
                            Permissions {
                                read: readable,
                                write: false,
                                execute: false,
                            },
                        )
                        .unwrap();
                } else {
                    memory.unmap(data + page, page).unwrap();
                }

                let mut native_state = initial.clone();
                let mut scalar_state = initial.clone();
                let outcome = memory
                    .with_executable_bytes(code, |code_bytes| {
                        jit.step_or_prepare_memory(&mut native_state, code_bytes)
                    })
                    .unwrap()
                    .unwrap();
                let StepOutcome::CheckedRead(read) = outcome else {
                    panic!("no pending qword read")
                };
                assert_eq!(read.address(), address);
                assert_eq!(native_state, initial);
                let mut data_bytes = [0; 8];
                let result = memory
                    .read(read.address(), &mut data_bytes)
                    .map_err(ScalarStepError::Read);
                match result {
                    Ok(()) => {
                        assert!(scalar_state.step(&mut memory).is_ok());
                        assert_eq!(u64::from_le_bytes(data_bytes), value);
                        read.commit(&mut native_state, u64::from_le_bytes(data_bytes))
                            .unwrap();
                    }
                    Err(error) => assert_eq!(scalar_state.step(&mut memory), Err(error)),
                }
                assert_eq!(native_state, scalar_state);
            }
        }

        // The effective address itself wraps; the runtime checks the resulting span.
        let mut state = ScalarState::new(code);
        state.regs[0] = u64::MAX - 3;
        let before = state.clone();
        let wrapped = jit
            .step_or_prepare_memory(&mut state, &[0x48, 0x8b, 0x40, 8])
            .unwrap();
        assert!(matches!(wrapped, StepOutcome::CheckedRead(read) if read.address() == 4));
        assert_eq!(state, before);
        assert_eq!(jit.cache.used(), 8); // reuses one generated ADD + RET leaf
    }

    // spec: A64A-AMD64-15
    #[test]
    fn checked_transfers_admit_only_simple_canonical_disp8() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1000);
        let before = state.clone();
        for bytes in [
            &[0x8a, 0x60, 0x08][..],         // AH load
            &[0x65, 0x48, 0x8b, 0x40, 0x08], // GS override
            &[0x67, 0x48, 0x8b, 0x40, 0x08], // address width override
            &[0x4a, 0x8b, 0x40, 0x08],       // redundant REX.X
            &[0xf0, 0x48, 0x8b, 0x40, 0x08], // LOCK
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-15
    #[test]
    fn checked_write_matches_scalar_qword_and_retires_only_after_the_store() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let code = 0x1_2345_0000;
        let data = code + PAGE_SIZE as u64;
        let mut jit = RegisterJit::new().unwrap();
        for (bytes, base, src, bias) in [
            ([0x48, 0x89, 0x48, 8], 0, 1, -8i64),   // [rax+8], rcx
            ([0x4d, 0x89, 0x4a, 0xf8], 10, 9, 8),   // [r10-8], r9
            ([0x48, 0x89, 0x40, 0], 0, 0, 0),       // [rax+0], rax
            ([0x49, 0x89, 0x4d, 0x80], 13, 1, 128), // [r13-128], rcx
            ([0x4c, 0x89, 0x40, 0x7f], 0, 8, -127), // [rax+127], r8
        ] {
            let rw = Permissions {
                read: true,
                write: true,
                execute: false,
            };
            let mut memory = GuestAddressSpace::new(2);
            memory.map_zeroed(code, 2 * PAGE_SIZE as u64, rw).unwrap();
            memory.write(code, &bytes).unwrap();
            memory
                .protect(
                    code,
                    PAGE_SIZE as u64,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();

            let mut state = ScalarState::new(code);
            state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3210 + i as u64);
            state.regs[base] = data.wrapping_add_signed(bias);
            state.rflags = 0x893;
            state.xmm = std::array::from_fn(|i| [0x50 + i as u8; 16]);
            state.mxcsr = 0x2041;
            let before = state.clone();
            assert!(!jit.step(&mut state, &bytes).unwrap());
            let result = memory
                .with_executable_bytes(code, |code_bytes| {
                    jit.step_or_prepare_memory(&mut state, code_bytes)
                })
                .unwrap()
                .unwrap();
            let StepOutcome::CheckedWrite(write) = result else {
                panic!("no pending qword write")
            };
            assert_eq!(write.address(), data);
            assert_eq!(write.value(), before.regs[src]);
            let mut observed = [0; 8];
            memory.read(data, &mut observed).unwrap();
            assert_eq!(observed, [0; 8]);
            assert_eq!(state, before);

            let mut scalar = before.clone();
            scalar.step(&mut memory).unwrap();
            memory.read(data, &mut observed).unwrap();
            assert_eq!(observed, write.value().to_le_bytes());
            memory.write(data, &[0; 8]).unwrap();
            memory
                .write(write.address(), &write.value().to_le_bytes())
                .unwrap();
            write.commit(&mut state);
            let mut native = [0; 8];
            memory.read(data, &mut native).unwrap();
            assert_eq!(native, observed);
            assert_eq!(state, scalar);
        }
        assert_eq!(jit.cache.used(), 8);
    }

    // spec: A64A-AMD64-28
    #[test]
    fn checked_stack_register_moves_match_scalar_full_state_after_access() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let code = 0x1_2345_0000;
        let stack = code + PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let instructions = [0x41, 0x54, 0x52, 0x41, 0x5c, 0x59]; // push r12; push rdx; pop r12; pop rcx
        let mut spaces = [GuestAddressSpace::new(2), GuestAddressSpace::new(2)];
        for space in &mut spaces {
            space.map_zeroed(code, 2 * PAGE_SIZE as u64, rw).unwrap();
            space.write(code, &instructions).unwrap();
            space
                .protect(
                    code,
                    PAGE_SIZE as u64,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();
        }
        let top = stack + 128;
        let mut state = ScalarState::new(code);
        state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_def0 + i as u64);
        state.regs[RSP] = top;
        state.rflags = 0x893;
        state.xmm = std::array::from_fn(|i| [0x50 + i as u8; 16]);
        state.mxcsr = 0x2041;
        let mut scalar = state.clone();
        let mut jit = RegisterJit::new().unwrap();
        let old_r12 = state.regs[12];
        let old_rdx = state.regs[2];
        for (address, value, len) in [
            (top - 8, Some(old_r12), 2),
            (top - 16, Some(old_rdx), 1),
            (top - 16, None, 2),
            (top - 8, None, 1),
        ] {
            let before = state.clone();
            let (native, reference) = spaces.split_at_mut(1);
            let (native, reference) = (&mut native[0], &mut reference[0]);
            let step = native
                .with_executable_bytes(state.rip, |bytes| {
                    assert!(!jit.step(&mut state, bytes).unwrap());
                    jit.step_or_prepare_memory(&mut state, bytes)
                })
                .unwrap()
                .unwrap();
            assert_eq!(state, before);
            match (step, value) {
                (StepOutcome::CheckedWrite(write), Some(value)) => {
                    assert_eq!((write.address(), write.value()), (address, value));
                    native.write(address, &value.to_le_bytes()).unwrap();
                    write.commit(&mut state);
                }
                (StepOutcome::CheckedRead(read), None) => {
                    assert_eq!(read.address(), address);
                    let mut bytes = [0; 8];
                    native.read(address, &mut bytes).unwrap();
                    read.commit(&mut state, u64::from_le_bytes(bytes)).unwrap();
                }
                _ => panic!("wrong pending stack transfer"),
            }
            scalar.step(reference).unwrap();
            assert_eq!(state, scalar);
            assert_eq!(state.rip, before.rip + len);
            let mut actual = [0; 16];
            let mut expected = [0; 16];
            native.read(top - 16, &mut actual).unwrap();
            reference.read(top - 16, &mut expected).unwrap();
            assert_eq!(actual, expected);
        }
        assert_eq!(
            (state.regs[RSP], state.regs[12], state.regs[1]),
            (top, old_rdx, old_r12)
        );
        assert_eq!(jit.cache.used(), 8);
    }

    // spec: A64A-AMD64-28
    #[test]
    fn checked_stack_register_moves_decline_other_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1000);
        let before = state.clone();
        for bytes in [
            &[0x54][..],         // PUSH RSP
            &[0x5c],             // POP RSP
            &[0x66, 0x50],       // PUSH AX
            &[0x40, 0x58],       // redundant REX
            &[0x66, 0xff, 0x30], // PUSH word [rax]
            &[0x67, 0x8f, 0x00], // address-size POP [rax]
            &[0xf0, 0xff, 0x10], // LOCK CALL [rax]
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-30
    #[test]
    fn checked_direct_call_and_plain_return_match_scalar_state_after_access() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions, ScalarStep};

        let code = 0x1_2345_0000;
        let stack = code + PAGE_SIZE as u64;
        let top = stack + 128;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let instructions = [0xe8, 2, 0, 0, 0, 0x90, 0x90, 0xc3];
        let make_space = || {
            let mut space = GuestAddressSpace::new(2);
            space.map_zeroed(code, 2 * PAGE_SIZE as u64, rw).unwrap();
            space.write(code, &instructions).unwrap();
            space
                .protect(
                    code,
                    PAGE_SIZE as u64,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();
            space
        };
        let (mut native, mut reference) = (make_space(), make_space());

        let mut state = ScalarState::new(code);
        state.regs = std::array::from_fn(|i| 0x1234_5678_9abc_def0 + i as u64);
        state.regs[RSP] = top;
        state.rflags = 0x893;
        state.xmm = std::array::from_fn(|i| [0x50 + i as u8; 16]);
        state.mxcsr = 0x2041;
        let mut scalar = state.clone();
        let initial = state.clone();
        let mut jit = RegisterJit::new().unwrap();
        let call = native
            .with_executable_bytes(state.rip, |bytes| {
                assert!(!jit.step(&mut state, bytes).unwrap());
                jit.step_or_prepare_memory(&mut state, bytes)
            })
            .unwrap()
            .unwrap();
        let StepOutcome::CheckedWrite(write) = call else {
            panic!("no pending direct-call write")
        };
        assert_eq!(state, initial);
        assert_eq!((write.address(), write.value()), (top - 8, code + 5));
        native
            .write(write.address(), &write.value().to_le_bytes())
            .unwrap();
        write.commit(&mut state);
        assert_eq!(scalar.step(&mut reference), Ok(ScalarStep::Advanced));
        assert_eq!(state, scalar);
        assert_eq!((state.rip, state.regs[RSP]), (code + 7, top - 8));

        let ret = native
            .with_executable_bytes(state.rip, |bytes| {
                assert!(!jit.step(&mut state, bytes).unwrap());
                jit.step_or_prepare_memory(&mut state, bytes)
            })
            .unwrap()
            .unwrap();
        let StepOutcome::CheckedRead(read) = ret else {
            panic!("no pending return read")
        };
        assert_eq!(state, scalar);
        assert_eq!(read.address(), top - 8);
        let mut value = [0; 8];
        native.read(read.address(), &mut value).unwrap();
        read.commit(&mut state, u64::from_le_bytes(value)).unwrap();
        assert_eq!(scalar.step(&mut reference), Ok(ScalarStep::Returned));
        assert_eq!(state, scalar);
        assert_eq!((state.rip, state.regs[RSP]), (code + 5, top));
        assert_eq!(jit.cache.used(), 8);
    }

    // spec: A64A-AMD64-30
    #[test]
    fn checked_direct_call_and_plain_return_decline_other_encodings() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1000);
        let before = state.clone();
        for bytes in [
            &[0x66, 0xff, 0x10][..],   // CALL word [rax]
            &[0x40, 0xe8, 0, 0, 0, 0], // prefixed CALL rel32
            &[0xe8, 0, 0],             // incomplete relative displacement
            &[0x40, 0xc3],             // prefixed RET
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-7 A64A-AMD64-8 A64A-AMD64-9 A64A-AMD64-10 A64A-AMD64-11 A64A-AMD64-12 A64A-AMD64-13 A64A-AMD64-14
    #[test]
    fn other_valid_scalar_forms_leave_the_native_slice_untouched() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs[0] = 41;
        state.regs[1] = 59;
        let before = state.clone();
        for bytes in [
            &[0x48, 0xbc, 0, 0, 0, 0, 1, 0, 0, 0][..], // mov rsp, imm64
            &[0x67, 0x48, 0x8d, 0x04, 0x48],           // lea rax, [eax + ecx*2]
            &[0x48, 0x03, 0xc1],                       // alternate encoding of add rax, rcx
            &[0x48, 0x01, 0xcc],                       // add rsp, rcx
            &[0x48, 0x83, 0xd4, 1],                    // adc rsp, 1
            &[0x48, 0xff, 0xc4],                       // inc rsp
            &[0x48, 0x01, 0xe0],                       // add rax, rsp
            &[0x66, 0x48, 0x01, 0xc8],                 // redundant prefix on add rax, rcx
            &[0x48, 0x2b, 0xc1],                       // alternate encoding of sub rax, rcx
            &[0x48, 0x29, 0xcc],                       // sub rsp, rcx
            &[0x48, 0x83, 0xdc, 1],                    // sbb rsp, 1
            &[0x48, 0xff, 0xcc],                       // dec rsp
            &[0x48, 0x29, 0xe0],                       // sub rax, rsp
            &[0x66, 0x48, 0x29, 0xc8],                 // redundant prefix on sub rax, rcx
            &[0x48, 0x3b, 0xc1],                       // alternate encoding of cmp rax, rcx
            &[0x48, 0x39, 0xcc],                       // cmp rsp, rcx
            &[0x48, 0x39, 0xe0],                       // cmp rax, rsp
            &[0x66, 0x48, 0x39, 0xc8],                 // redundant prefix on cmp rax, rcx
            &[0x0f, 0x94, 0xc4],                       // sete ah (not spl)
            &[0x0f, 0x95, 0xc7],                       // setne bh (not dil)
            &[0x40, 0x0f, 0x94, 0xc4],                 // sete spl (not ah)
            &[0x66, 0x0f, 0x94, 0xc0],                 // redundant prefix on sete al
            &[0x0f, 0x92, 0xc4],                       // setb ah
            &[0x40, 0x0f, 0x93, 0xc4],                 // setae spl
            &[0x42, 0x0f, 0x92, 0xc0],                 // redundant REX.X on setb al
            &[0x0f, 0x90, 0xc4],                       // seto ah
            &[0x66, 0x0f, 0x9a, 0xc0],                 // redundant prefix on setp al
            &[0x48, 0x0f, 0x44, 0xe1],                 // cmove rsp, rcx
            &[0x48, 0x0f, 0x44, 0xc4],                 // cmove rax, rsp
            &[0x0f, 0x44, 0xc4],                       // cmove eax, esp
            &[0x4a, 0x0f, 0x44, 0xc1],                 // redundant REX.X on cmove rax, rcx
        ] {
            let mut reference = before.clone();
            reference.step_scalar(bytes).unwrap();
            assert!(!jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, before);
        }
        assert!(!jit.step(&mut state, &[0x48, 0x01, 0x08]).unwrap()); // add [rax], rcx
        assert!(!jit.step(&mut state, &[0x48, 0x29, 0x08]).unwrap()); // sub [rax], rcx
        assert!(!jit.step(&mut state, &[0x48, 0x39, 0x08]).unwrap()); // cmp [rax], rcx
        assert!(!jit.step(&mut state, &[0x0f, 0x94, 0x00]).unwrap()); // sete [rax]
        assert!(!jit.step(&mut state, &[0x0f, 0x93, 0x00]).unwrap()); // setae [rax]
        assert!(!jit.step(&mut state, &[0x48, 0x0f, 0x44, 0x01]).unwrap()); // cmove rax, [rcx]
        assert_eq!(state, before);
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-9 A64A-AMD64-10 A64A-AMD64-11 A64A-AMD64-14 A64A-AMD64-17 A64A-AMD64-19 A64A-AMD64-20 A64A-AMD64-23 A64A-AMD64-26 A64A-AMD64-29 A64A-AMD64-31 A64A-AMD64-33 A64A-AMD64-34
    #[test]
    fn native_register_integer_forms_match_the_scalar_step() {
        let mut jit = RegisterJit::new().unwrap();
        let cases: &[&[u8]] = &[
            &[0x83, 0xc0, 1],                            // add eax, 1
            &[0x48, 0x83, 0xc0, 0xff],                   // add rax, -1
            &[0x81, 0xc1, 0x78, 0x56, 0x34, 0x12],       // add ecx, 0x12345678
            &[0x48, 0x81, 0xc1, 0xff, 0xff, 0xff, 0x7f], // add rcx, 0x7fffffff
            &[0x05, 0x02, 0, 0, 0],                      // add eax, 2
            &[0x48, 0x2d, 0x03, 0, 0, 0],                // sub rax, 3
            &[0x83, 0xf8, 7],                            // cmp eax, 7
            &[0x48, 0x83, 0xf9, 0x80],                   // cmp rcx, -128
            &[0x11, 0xc8],                               // adc eax, ecx
            &[0x48, 0x19, 0xc8],                         // sbb rax, rcx
            &[0x83, 0xd0, 1],                            // adc eax, 1
            &[0x48, 0x83, 0xd8, 1],                      // sbb rax, 1
            &[0x83, 0xe0, 0x0f],                         // and eax, 15
            &[0x48, 0x83, 0xc8, 0x10],                   // or rax, 16
            &[0x83, 0xf0, 0xaa],                         // xor eax, -86
            &[0xf7, 0xc0, 0xff, 0, 0, 0],                // test eax, 255
            &[0x48, 0xa9, 1, 0, 0, 0],                   // test rax, 1
            &[0xff, 0xc0],                               // inc eax
            &[0x48, 0xff, 0xc8],                         // dec rax
            &[0xf7, 0xd0],                               // not eax
            &[0x48, 0xf7, 0xd8],                         // neg rax
            &[0xd1, 0xe0],                               // shl eax, 1
            &[0x41, 0xd1, 0xe0],                         // shl r8d, 1
            &[0x49, 0xd1, 0xe0],                         // shl r8, 1
            &[0x41, 0x83, 0xc0, 1],                      // add r8d, 1
            &[0x49, 0x83, 0xc0, 1],                      // add r8, 1
            &[0x48, 0xd1, 0xe8],                         // shr rax, 1
            &[0xc1, 0xf8, 4],                            // sar eax, 4
            &[0x48, 0xc1, 0xc0, 7],                      // rol rax, 7
            &[0xd3, 0xc8],                               // ror eax, cl
            &[0xd1, 0xd0],                               // rcl eax, 1
            &[0x0f, 0xa4, 0xc8, 0x04],                   // shld eax, ecx, 4
            &[0x48, 0xc1, 0xe0, 32],                     // shl rax, 32
            &[0xc1, 0xe0, 32],                           // shl eax, 32 masks to 0
            &[0x0f, 0xb6, 0xc1],                         // movzx eax, cl
            &[0x0f, 0xb7, 0xc1],                         // movzx eax, cx
            &[0x48, 0x0f, 0xb6, 0xc1],                   // movzx rax, cl
            &[0x0f, 0xbe, 0xc1],                         // movsx eax, cl
            &[0x48, 0x0f, 0xbf, 0xc1],                   // movsx rax, cx
            &[0x48, 0x63, 0xc1],                         // movsxd rax, ecx
            &[0x98],                                     // cwde
            &[0x48, 0x98],                               // cdqe
            &[0x99],                                     // cdq
            &[0x48, 0x99],                               // cqo
            &[0x0f, 0xaf, 0xc1],                         // imul eax, ecx
            &[0x48, 0x0f, 0xaf, 0xc1],                   // imul rax, rcx
            &[0x48, 0xf7, 0xe1],                         // mul rcx
            &[0x48, 0xf7, 0xe9],                         // imul rcx
            &[0xf6, 0xe1],                               // mul cl
            &[0x6b, 0xc1, 0xfd],                         // imul eax, ecx, -3
            &[0x69, 0xc1, 0x00, 0x00, 0x01, 0x00],       // imul eax, ecx, 65536
            &[0x87, 0xc8],                               // xchg eax, ecx
            &[0x91],                                     // xchg eax, ecx
            &[0x48, 0x87, 0xc8],                         // xchg rax, rcx
            &[0x0f, 0xc8],                               // bswap eax
            &[0x48, 0x0f, 0xc9],                         // bswap rcx
            &[0x0f, 0x44, 0xc1],                         // cmove eax, ecx
            &[0x90],                                     // nop
            &[0x0f, 0x1f, 0x00],                         // nop dword [rax]
            &[0xf3, 0x90],                               // pause
        ];
        for bytes in cases {
            for flags in [0x202, 0x203, 0x8d7, 0x246] {
                let mut state = ScalarState::new(0x1_2345_6000);
                state.regs = std::array::from_fn(|i| 0xfedc_ba98_7654_3200 + i as u64 * 0x11);
                state.regs[0] = 0xffff_ffff_8000_00f3;
                state.regs[1] = 0x1111_2222_0000_0021;
                state.rflags = flags;
                state.xmm[0] = [0x5a; 16];
                state.mxcsr = 0x2041;
                let mut scalar = state.clone();
                scalar.step_scalar(bytes).unwrap();
                assert!(
                    jit.step(&mut state, bytes).unwrap(),
                    "declined {bytes:02x?}"
                );
                assert_eq!(state, scalar, "mismatch {bytes:02x?} flags {flags:#x}");
            }
        }
        // The low word is negative while the low dword is positive.
        for bytes in [
            &[0x48, 0x0f, 0xbf, 0xc1][..], // movsx rax, cx
            &[0x48, 0x63, 0xc1],           // movsxd rax, ecx
        ] {
            let mut state = ScalarState::new(0x1_2345_6000);
            state.regs[1] = 0x0000_0000_0000_8000;
            let mut scalar = state.clone();
            scalar.step_scalar(bytes).unwrap();
            assert!(jit.step(&mut state, bytes).unwrap());
            assert_eq!(state, scalar, "mismatch {bytes:02x?}");
        }
        assert_ne!(
            jit.extend_entries[7].unwrap(),
            jit.extend_entries[8].unwrap()
        );
        let mut state = ScalarState::new(0x1_2345_6000);
        state.regs[0] = 0x1234_5678_9abc_def0;
        let before = state.clone();
        for bytes in [
            &[0x83, 0xc4, 1][..],      // add esp, 1
            &[0x48, 0x83, 0xc0][..],   // truncated add rax, imm8
            &[0x00, 0xe0],             // add al, ah
            &[0x40, 0xf7, 0xe1],       // redundant REX on mul rcx
            &[0x0f, 0xaf, 0x01],       // imul eax, [rcx]
            &[0x0f, 0xbe, 0xc4],       // movsx eax, ah
            &[0x40, 0xff, 0xc0],       // redundant REX on inc eax
            &[0x44, 0xd1, 0xe0],       // redundant REX.R on shl eax, 1
            &[0x4c, 0xd1, 0xe0],       // redundant REX.WR on shl rax, 1
            &[0xd1, 0xf0],             // sal eax, 1 alias of shl
            &[0xd1, 0x10],             // rcl dword [rax], 1
            &[0x0f, 0xa4, 0x01, 0x04], // shld [rcx], eax, 4
        ] {
            assert!(!jit.step(&mut state, bytes).unwrap(), "{bytes:02x?}");
            assert_eq!(state, before);
        }
    }

    // spec: A64A-AMD64-31 EXEC-AMD64-54
    #[test]
    fn native_cpuid_and_rdtsc_match_the_scalar_step() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs = [
            0xffff_ffff_0000_0000,
            0x1111_1111_1111_1111,
            0x2222_2222_2222_2222,
            0x3333_3333_3333_3333,
            0,
            0,
            0,
            0,
            0x4444_4444_4444_4444,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        state.rflags = 0xed7;
        let mut reference = state.clone();
        reference.step_scalar(&[0x0f, 0xa2]).unwrap();
        assert!(jit.step(&mut state, &[0x0f, 0xa2]).unwrap());
        assert_eq!(state, reference);
        assert_eq!(state.regs[0], 1);
        assert_eq!(state.regs[8], 0x4444_4444_4444_4444);

        state.regs[0] = 1;
        state.regs[1] = 0;
        let mut reference = state.clone();
        reference.step_scalar(&[0x0f, 0xa2]).unwrap();
        assert!(jit.step(&mut state, &[0x0f, 0xa2]).unwrap());
        assert_eq!(state, reference);
        let ecx = state.regs[1] as u32;
        let features = state.regs[2] as u32;
        assert_ne!(features & (1 << 0), 0, "fpu");
        assert_ne!(features & (1 << 26), 0, "sse2");
        assert_eq!(features & (1 << 23), 0, "mmx");
        assert_ne!(ecx & (1 << 9), 0, "ssse3");
        assert_ne!(ecx & (1 << 23), 0, "popcnt");
        assert_eq!(ecx & (1 << 28), 0, "avx");

        let flags = state.rflags;
        assert!(jit.step(&mut state, &[0x0f, 0x31]).unwrap());
        let first = state.regs[0] | (state.regs[2] << 32);
        assert_eq!(state.regs[0] >> 32, 0);
        assert_eq!(state.regs[2] >> 32, 0);
        assert_eq!(state.rflags, flags);
        assert!(jit.step(&mut state, &[0x0f, 0x31]).unwrap());
        let second = state.regs[0] | (state.regs[2] << 32);
        assert!(second > first);
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-31
    #[test]
    fn native_cpuid_and_rdtsc_decline_prefixed_forms() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.regs[0] = 1;
        let before = state.clone();
        for bytes in [
            &[0x66, 0x0f, 0xa2][..],
            &[0xf3, 0x0f, 0xa2],
            &[0x40, 0x0f, 0xa2],
            &[0x66, 0x0f, 0x31],
            &[0xf3, 0x0f, 0x31],
            &[0x40, 0x0f, 0x31],
            &[0x0f, 0x01, 0xf9], // rdtscp
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
        assert_eq!(jit.cache.used(), 0);
    }

    // spec: A64A-AMD64-28 A64A-AMD64-31 A64A-AMD64-33
    #[test]
    fn native_endbr_flag_shift_and_checked_stack_flags_match_the_scalar_step() {
        let mut jit = RegisterJit::new().unwrap();
        let mut state = ScalarState::new(0x1_2345_0000);
        state.rflags = 0x247;
        let mut reference = state.clone();
        reference.step_scalar(&[0xf3, 0x0f, 0x1e, 0xfa]).unwrap();
        assert!(jit.step(&mut state, &[0xf3, 0x0f, 0x1e, 0xfa]).unwrap());
        assert_eq!(state, reference);

        state.regs[0] = 0xaa;
        reference = state.clone();
        reference.step_scalar(&[0x9f]).unwrap();
        assert!(jit.step(&mut state, &[0x9f]).unwrap());
        assert_eq!(state, reference);

        state.regs[0] = 0x8000_0000_0000_0001;
        state.rflags |= 1;
        reference = state.clone();
        reference.step_scalar(&[0x48, 0xd1, 0xd0]).unwrap();
        assert!(jit.step(&mut state, &[0x48, 0xd1, 0xd0]).unwrap());
        assert_eq!(state, reference);

        state.regs[0] = 0x1234;
        state.regs[1] = 0xab;
        reference = state.clone();
        reference
            .step_scalar(&[0x48, 0x0f, 0xa4, 0xc8, 0x04])
            .unwrap();
        assert!(
            jit.step(&mut state, &[0x48, 0x0f, 0xa4, 0xc8, 0x04])
                .unwrap()
        );
        assert_eq!(state, reference);

        state.regs[4] = 0x2_0000_0000;
        let outcome = jit.step_or_prepare_memory(&mut state, &[0x9c]).unwrap();
        match outcome {
            StepOutcome::CheckedWrite(write) => {
                assert_eq!(write.address(), 0x1_ffff_fff8);
                assert_eq!(write.value(), state.rflags | 2);
                write.commit(&mut state);
                assert_eq!(state.regs[4], 0x1_ffff_fff8);
            }
            _ => panic!("pushfq must prepare a checked stack write"),
        }

        const IF: u64 = 1 << 9;
        const AC: u64 = 1 << 18;
        const ID: u64 = 1 << 21;
        state.rflags = 0x202;
        state.regs[4] = 0x2_0000_0000;
        let outcome = jit.step_or_prepare_memory(&mut state, &[0x9d]).unwrap();
        match outcome {
            StepOutcome::CheckedRead(read) => {
                assert_eq!(read.address(), 0x2_0000_0000);
                assert!(matches!(
                    read.finish(&mut state, 0).unwrap(),
                    ReadFollow::Done
                ));
            }
            _ => panic!("popfq must prepare a checked stack read"),
        }
        assert_eq!(state.rflags & IF, IF);
        assert_eq!(state.regs[4], 0x2_0000_0008);

        state.rflags = 0x202;
        state.regs[4] = 0x2_0000_0000;
        let outcome = jit.step_or_prepare_memory(&mut state, &[0x9d]).unwrap();
        match outcome {
            StepOutcome::CheckedRead(read) => {
                assert!(matches!(
                    read.finish(&mut state, AC | ID).unwrap(),
                    ReadFollow::Done
                ));
            }
            _ => panic!("popfq must prepare a checked stack read"),
        }
        assert_eq!(state.rflags & (AC | ID | IF), AC | ID | IF);
    }

    fn retire_memory(
        jit: &mut RegisterJit,
        state: &mut ScalarState,
        memory: &mut adv_cpu_core::amd64::GuestAddressSpace,
        code: u64,
        bytes: &[u8],
    ) {
        let outcome = memory
            .with_executable_bytes(code, |bytes| jit.step_or_prepare_memory(state, bytes))
            .unwrap()
            .unwrap();
        match outcome {
            StepOutcome::CheckedRead(mut read) => loop {
                let mut raw = [0; 8];
                memory
                    .read(read.address(), &mut raw[..read.width()])
                    .unwrap();
                match read.finish(state, u64::from_le_bytes(raw)).unwrap() {
                    ReadFollow::Done => break,
                    ReadFollow::Read(next) => read = next,
                    ReadFollow::Write(write) => {
                        memory
                            .write(
                                write.address(),
                                &write.value().to_le_bytes()[..write.width()],
                            )
                            .unwrap();
                        write.commit(state);
                        break;
                    }
                }
            },
            StepOutcome::CheckedWrite(write) => {
                memory
                    .write(
                        write.address(),
                        &write.value().to_le_bytes()[..write.width()],
                    )
                    .unwrap();
                write.commit(state);
            }
            StepOutcome::CheckedModify(modify) => {
                let mut raw = [0; 8];
                memory
                    .read(modify.address(), &mut raw[..modify.width()])
                    .unwrap();
                if let Some(write) = jit
                    .finish_modify(state, modify, u64::from_le_bytes(raw))
                    .unwrap()
                {
                    memory
                        .write(
                            write.address(),
                            &write.value().to_le_bytes()[..write.width()],
                        )
                        .unwrap();
                    write.commit(state);
                }
            }
            StepOutcome::Native => {}
            other => panic!(
                "expected a checked memory step for {bytes:02x?}, got {}",
                match other {
                    StepOutcome::Declined => "declined",
                    StepOutcome::Native => "native",
                    _ => "other",
                }
            ),
        }
    }

    // spec: A64A-AMD64-7 A64A-AMD64-15
    #[test]
    fn checked_integer_memory_matches_scalar_loads_stores_and_alu() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let code = 0x1_2345_0000;
        let data = code + PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let cases: &[&[u8]] = &[
            &[0x48, 0x8b, 0x00],                         // mov rax, [rax]
            &[0x8b, 0x40, 0x08],                         // mov eax, [rax+8]
            &[0x48, 0x8b, 0x44, 0x24, 0x08],             // mov rax, [rsp+8]
            &[0x4c, 0x8b, 0x04, 0x48],                   // mov r8, [rax+rcx*2]
            &[0x48, 0x8b, 0x80, 0x10, 0, 0, 0],          // mov rax, [rax+16]
            &[0x48, 0x89, 0x08],                         // mov [rax], rcx
            &[0x89, 0x48, 0x04],                         // mov [rax+4], ecx
            &[0x48, 0x89, 0x60, 0x08],                   // mov [rax+8], rsp
            &[0x03, 0x00],                               // add eax, [rax]
            &[0x48, 0x03, 0x00],                         // add rax, [rax]
            &[0x01, 0x08],                               // add [rax], ecx
            &[0x48, 0x01, 0x08],                         // add [rax], rcx
            &[0x83, 0x00, 0x05],                         // add dword [rax], 5
            &[0x48, 0x83, 0x00, 0xfb],                   // add qword [rax], -5
            &[0x2b, 0x00],                               // sub eax, [rax]
            &[0x29, 0x08],                               // sub [rax], ecx
            &[0x3b, 0x00],                               // cmp eax, [rax]
            &[0x39, 0x08],                               // cmp [rax], ecx
            &[0x48, 0x39, 0x08],                         // cmp [rax], rcx
            &[0x23, 0x00],                               // and eax, [rax]
            &[0x21, 0x08],                               // and [rax], ecx
            &[0x0b, 0x00],                               // or eax, [rax]
            &[0x09, 0x08],                               // or [rax], ecx
            &[0x33, 0x00],                               // xor eax, [rax]
            &[0x31, 0x08],                               // xor [rax], ecx
            &[0x85, 0x08],                               // test [rax], ecx
            &[0x48, 0x85, 0x08],                         // test [rax], rcx
            &[0x13, 0x00],                               // adc eax, [rax]
            &[0x11, 0x08],                               // adc [rax], ecx
            &[0x1b, 0x00],                               // sbb eax, [rax]
            &[0x19, 0x08],                               // sbb [rax], ecx
            &[0xff, 0x00],                               // inc dword [rax]
            &[0x48, 0xff, 0x08],                         // dec qword [rax]
            &[0xf7, 0x10],                               // not dword [rax]
            &[0x48, 0xf7, 0x18],                         // neg qword [rax]
            &[0x81, 0x20, 0xff, 0x00, 0xff, 0x00],       // and dword [rax], 0xff00ff
            &[0x48, 0xf7, 0x00, 0x0f, 0, 0, 0],          // test qword [rax], 15
            &[0x8a, 0x08],                               // mov cl, [rax]
            &[0x88, 0x08],                               // mov [rax], cl
            &[0x66, 0x8b, 0x08],                         // mov cx, [rax]
            &[0x66, 0x89, 0x08],                         // mov [rax], cx
            &[0xd1, 0x20],                               // shl dword [rax], 1
            &[0x48, 0xd1, 0x28],                         // shr qword [rax], 1
            &[0xc1, 0x38, 0x04],                         // sar dword [rax], 4
            &[0x48, 0xd3, 0x00],                         // rol qword [rax], cl
            &[0x0f, 0xb6, 0x08],                         // movzx ecx, byte [rax]
            &[0x48, 0x0f, 0xbe, 0x08],                   // movsx rcx, byte [rax]
            &[0x0f, 0xb7, 0x08],                         // movzx ecx, word [rax]
            &[0x48, 0x63, 0x08],                         // movsxd rcx, dword [rax]
            &[0x0f, 0x44, 0x08],                         // cmove ecx, [rax]
            &[0x48, 0x0f, 0x45, 0x08],                   // cmovne rcx, [rax]
            &[0x02, 0x08],                               // add cl, [rax]
            &[0x00, 0x08],                               // add [rax], al
            &[0x80, 0x00, 0x05],                         // add byte [rax], 5
            &[0x66, 0x03, 0x08],                         // add cx, [rax]
            &[0x66, 0x29, 0x08],                         // sub [rax], cx
            &[0x66, 0x83, 0x38, 0x07],                   // cmp word [rax], 7
            &[0x20, 0x08],                               // and [rax], al
            &[0x08, 0x08],                               // or [rax], al
            &[0x30, 0x08],                               // xor [rax], al
            &[0x84, 0x08],                               // test [rax], al
            &[0xfe, 0x00],                               // inc byte [rax]
            &[0xf6, 0x18],                               // neg byte [rax]
            &[0x66, 0xff, 0x08],                         // dec word [rax]
            &[0x0f, 0xba, 0x20, 0x03],                   // bt dword [rax], 3
            &[0x0f, 0xba, 0x28, 0x01],                   // bts dword [rax], 1
            &[0x0f, 0xa3, 0x08],                         // bt dword [rax], ecx
            &[0x48, 0x0f, 0xab, 0x08],                   // bts qword [rax], rcx
            &[0x66, 0x0f, 0xb3, 0x08],                   // btr word [rax], cx
            &[0xc7, 0x00, 0x78, 0x56, 0x34, 0x12],       // mov dword [rax], 0x12345678
            &[0x48, 0xc7, 0x00, 0xff, 0xff, 0xff, 0xff], // mov qword [rax], -1
            &[0xc6, 0x00, 0x5a],                         // mov byte [rax], 0x5a
            &[0x66, 0xc7, 0x00, 0x34, 0x12],             // mov word [rax], 0x1234
            &[0x0f, 0x94, 0x00],                         // sete byte [rax]
            &[0x0f, 0x95, 0x00],                         // setne byte [rax]
            &[0x87, 0x08],                               // xchg [rax], ecx
            &[0x48, 0x87, 0x08],                         // xchg [rax], rcx
            &[0x0f, 0xaf, 0x08],                         // imul ecx, [rax]
            &[0x48, 0x0f, 0xaf, 0x08],                   // imul rcx, [rax]
            &[0x66, 0x0f, 0xaf, 0x08],                   // imul cx, [rax]
            &[0x40, 0x8a, 0x30],                         // mov sil, [rax]
            &[0x40, 0x88, 0x30],                         // mov [rax], sil
            &[0x40, 0x00, 0x30],                         // add [rax], sil
            &[0x0f, 0xbc, 0x08],                         // bsf ecx, [rax]
            &[0x48, 0x0f, 0xbd, 0x08],                   // bsr rcx, [rax]
            &[0xd0, 0x20],                               // shl byte [rax], 1
            &[0x66, 0xd1, 0x28],                         // shr word [rax], 1
            &[0xc0, 0x38, 0x04],                         // sar byte [rax], 4
        ];
        let mut jit = RegisterJit::new().unwrap();
        for bytes in cases {
            let mut native_mem = GuestAddressSpace::new(2);
            let mut scalar_mem = GuestAddressSpace::new(2);
            for memory in [&mut native_mem, &mut scalar_mem] {
                memory.map_zeroed(code, 2 * PAGE_SIZE as u64, rw).unwrap();
                memory.write(code, bytes).unwrap();
                memory
                    .write(data, &0x0123_4567_89ab_cdefu64.to_le_bytes())
                    .unwrap();
                memory
                    .write(data + 8, &0xfedc_ba98_7654_3210u64.to_le_bytes())
                    .unwrap();
                memory
                    .protect(
                        code,
                        PAGE_SIZE as u64,
                        Permissions {
                            read: true,
                            write: false,
                            execute: true,
                        },
                    )
                    .unwrap();
            }
            let mut state = ScalarState::new(code);
            state.regs = std::array::from_fn(|i| 0x1000 + i as u64);
            state.regs[0] = data;
            state.regs[1] = 2;
            state.regs[4] = data;
            state.rflags = 0x203;
            let mut scalar = state.clone();
            retire_memory(&mut jit, &mut state, &mut native_mem, code, bytes);
            scalar.step(&mut scalar_mem).unwrap();
            assert_eq!(state, scalar, "state {bytes:02x?}");
            let mut native_bytes = [0; 16];
            let mut scalar_bytes = [0; 16];
            native_mem.read(data, &mut native_bytes).unwrap();
            scalar_mem.read(data, &mut scalar_bytes).unwrap();
            assert_eq!(
                native_bytes, scalar_bytes,
                "memory {bytes:02x?} native {native_bytes:02x?} scalar {scalar_bytes:02x?}"
            );
        }

        for bytes in [
            &[0x48, 0x8d, 0x44, 0x48, 0x01][..], // lea rax, [rax+rcx*2+1]
            &[0x8d, 0x04, 0x48],                 // lea eax, [rax+rcx*2]
            &[0x48, 0x8d, 0x04, 0x24],           // lea rax, [rsp]
            &[0x48, 0x8d, 0x05, 0x10, 0, 0, 0],  // lea rax, [rip+16]
        ] {
            let mut state = ScalarState::new(code);
            state.regs[0] = u64::MAX - 8;
            state.regs[1] = 7;
            state.regs[4] = data;
            state.rflags = 0x8d7;
            let mut scalar = state.clone();
            scalar.step_scalar(bytes).unwrap();
            assert!(jit.step(&mut state, bytes).unwrap(), "{bytes:02x?}");
            assert_eq!(state, scalar, "{bytes:02x?}");
        }
    }

    // spec: A64A-AMD64-14 A64A-AMD64-15
    #[test]
    fn checked_memory_cmov_uses_the_encoded_condition() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let code = 0x1_2345_0000;
        let data = code + PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        // ZF set and SF==OF makes equal true and signed-less false. The swapped
        // flags make equal false and signed-less true.
        let flags = [0x242, 0x282, 0x203, 0x8d7];
        let mut jit = RegisterJit::new().unwrap();
        for opcode in 0x40u8..=0x4f {
            let dword = [0x0f, opcode, 0x08];
            let qword = [0x48, 0x0f, opcode, 0x08];
            for bytes in [&dword[..], &qword[..]] {
                for rflags in flags {
                    let mut native_mem = GuestAddressSpace::new(2);
                    let mut scalar_mem = GuestAddressSpace::new(2);
                    for memory in [&mut native_mem, &mut scalar_mem] {
                        memory.map_zeroed(code, 2 * PAGE_SIZE as u64, rw).unwrap();
                        memory.write(code, bytes).unwrap();
                        memory
                            .write(data, &0x0123_4567_89ab_cdefu64.to_le_bytes())
                            .unwrap();
                        memory
                            .protect(
                                code,
                                PAGE_SIZE as u64,
                                Permissions {
                                    read: true,
                                    write: false,
                                    execute: true,
                                },
                            )
                            .unwrap();
                    }
                    let mut state = ScalarState::new(code);
                    state.regs = std::array::from_fn(|i| 0xf000_0000_0000_1000 + i as u64);
                    state.regs[0] = data;
                    state.rflags = rflags;
                    let mut scalar = state.clone();
                    retire_memory(&mut jit, &mut state, &mut native_mem, code, bytes);
                    scalar.step(&mut scalar_mem).unwrap();
                    assert_eq!(state, scalar, "state {bytes:02x?} flags {rflags:#x}");
                }
            }
        }
    }

    // spec: A64A-AMD64-15
    #[test]
    fn checked_memory_fault_preserves_state_and_destination() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let code = 0x2000;
        let mut jit = RegisterJit::new().unwrap();
        let mut memory = GuestAddressSpace::new(1);
        memory
            .map_zeroed(
                code,
                PAGE_SIZE as u64,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let bytes = [0x48, 0x01, 0x08]; // add [rax], rcx
        memory.write(code, &bytes).unwrap();
        memory
            .protect(
                code,
                PAGE_SIZE as u64,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        let mut state = ScalarState::new(code);
        state.regs[0] = 0x8000;
        state.regs[1] = 3;
        state.rflags = 0x202;
        let before = state.clone();
        let outcome = memory
            .with_executable_bytes(code, |code_bytes| {
                jit.step_or_prepare_memory(&mut state, code_bytes)
            })
            .unwrap()
            .unwrap();
        let StepOutcome::CheckedModify(modify) = outcome else {
            panic!("expected modify")
        };
        let mut raw = [0; 8];
        assert!(memory.read(modify.address(), &mut raw).is_err());
        assert_eq!(state, before);
    }

    // spec: A64A-AMD64-9 A64A-AMD64-17
    #[test]
    fn native_narrow_register_alu_matches_the_scalar_step() {
        let mut jit = RegisterJit::new().unwrap();
        for bytes in [
            &[0x00, 0xc8][..],
            &[0x02, 0xc8],
            &[0x80, 0xc0, 0x05],
            &[0x66, 0x01, 0xc8],
            &[0x66, 0x83, 0xc0, 0x07],
            &[0x28, 0xc8],
            &[0x38, 0xc1],
            &[0x20, 0xc8],
            &[0x08, 0xc8],
            &[0x30, 0xc8],
            &[0x84, 0xc8],
            &[0xfe, 0xc0],
            &[0xf6, 0xd8],
            &[0x66, 0xff, 0xc8],
            &[0xd0, 0xe0],
            &[0x66, 0xd1, 0xe8],
            &[0xc0, 0xf8, 0x03],
            &[0x0f, 0xa3, 0xc8],
            &[0x48, 0x0f, 0xab, 0xc1],
            &[0x0f, 0xba, 0xe0, 0x03],
            &[0x0f, 0xbc, 0xc1],
            &[0x48, 0x0f, 0xbd, 0xc1],
            &[0x66, 0x98],
            &[0x66, 0x99],
            &[0xf8],
            &[0xf9],
            &[0xf5],
            &[0xfc],
            &[0xfd],
        ] {
            for flags in [0x202, 0x203, 0x8d7] {
                let mut state = ScalarState::new(0x1_2345_6000);
                state.regs[0] = 0xffff_ffff_8000_00f3;
                state.regs[1] = 0x1111_2222_0000_0021;
                state.rflags = flags;
                let mut scalar = state.clone();
                scalar.step_scalar(bytes).unwrap();
                assert!(jit.step(&mut state, bytes).unwrap(), "{bytes:02x?}");
                assert_eq!(state, scalar, "{bytes:02x?} flags {flags:#x}");
            }
        }
    }

    // spec: A64A-AMD64-18 A64A-AMD64-30
    #[test]
    fn checked_control_and_flag_forms_match_the_scalar_step() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let code = 0x1_2345_0000;
        let data = code + PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut jit = RegisterJit::new().unwrap();
        for bytes in [
            &[0xff, 0x20][..],               // jmp [rax]
            &[0xff, 0xd1],                   // call rcx
            &[0xc2, 0x08, 0x00],             // ret 8
            &[0xc9],                         // leave
            &[0x6a, 0xf8],                   // push -8
            &[0x68, 0x78, 0x56, 0x34, 0x12], // push 0x12345678
        ] {
            let mut native_mem = GuestAddressSpace::new(2);
            let mut scalar_mem = GuestAddressSpace::new(2);
            for memory in [&mut native_mem, &mut scalar_mem] {
                memory.map_zeroed(code, 2 * PAGE_SIZE as u64, rw).unwrap();
                memory.write(code, bytes).unwrap();
                memory.write(data, &code.to_le_bytes()).unwrap();
                memory
                    .protect(
                        code,
                        PAGE_SIZE as u64,
                        Permissions {
                            read: true,
                            write: false,
                            execute: true,
                        },
                    )
                    .unwrap();
            }
            let mut state = ScalarState::new(code);
            state.regs[0] = data;
            state.regs[1] = code;
            state.regs[4] = data + 16;
            state.regs[5] = data;
            let mut scalar = state.clone();
            retire_memory(&mut jit, &mut state, &mut native_mem, code, bytes);
            scalar.step(&mut scalar_mem).unwrap();
            assert_eq!(state, scalar, "state {bytes:02x?}");
        }

        let mut state = ScalarState::new(code);
        state.regs[1] = code;
        let mut scalar = state.clone();
        scalar.step_scalar(&[0xff, 0xe1]).unwrap();
        assert!(jit.step(&mut state, &[0xff, 0xe1]).unwrap());
        assert_eq!(state, scalar);
    }

    // spec: A64A-AMD64-15 A64A-AMD64-27 A64A-AMD64-34
    #[test]
    fn narrow_moves_bit_scans_and_memory_faults_match_scalar_behavior() {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};

        let mut jit = RegisterJit::new().unwrap();
        for bytes in [
            &[0xb0, 0x5a][..],
            &[0xb1, 0xa5],
            &[0x88, 0xc8],
            &[0x8a, 0xc1],
            &[0x40, 0x88, 0xc5],
            &[0x66, 0xb8, 0x34, 0x12],
            &[0x66, 0x89, 0xc8],
            &[0x66, 0x8b, 0xc1],
            &[0x41, 0xb0, 0x11],
            &[0x66, 0x41, 0xb8, 0x78, 0x56],
            &[0x0f, 0xbc, 0xc1],
            &[0x0f, 0xbd, 0xc1],
            &[0x66, 0x0f, 0xbc, 0xc1],
            &[0x48, 0x0f, 0xbc, 0xc1],
            &[0x0f, 0xa3, 0xc8],
            &[0x0f, 0xbb, 0xc8],
            &[0x66, 0x0f, 0xab, 0xc8],
            &[0x48, 0x0f, 0xb3, 0xc8],
            &[0x0f, 0xba, 0xf0, 0x1f],
            &[0x48, 0x0f, 0xba, 0xe8, 0x3f],
        ] {
            for source in [0u64, 1, 0x8000, 0xffff_ffff_8000_0001] {
                let mut state = ScalarState::new(0x1000);
                state.regs[0] = 0xfedc_ba98_7654_3210;
                state.regs[1] = source;
                state.rflags = 0x8d7;
                let mut scalar = state.clone();
                scalar.step_scalar(bytes).unwrap();
                assert!(jit.step(&mut state, bytes).unwrap(), "{bytes:02x?}");
                assert_eq!(state, scalar, "{bytes:02x?} source {source:#x}");
            }
        }

        let code = 0x3000;
        let mut memory = GuestAddressSpace::new(1);
        memory
            .map_zeroed(
                code,
                PAGE_SIZE as u64,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        for bytes in [
            &[0x0f, 0xba, 0x28, 0x01][..],
            &[0x87, 0x08],
            &[0xc7, 0x00, 0x01, 0x00, 0x00, 0x00],
            &[0x0f, 0x94, 0x00],
        ] {
            memory.write(code, bytes).unwrap();
            memory
                .protect(
                    code,
                    PAGE_SIZE as u64,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();
            let mut state = ScalarState::new(code);
            state.regs[0] = 0x8000;
            state.regs[1] = 7;
            let before = state.clone();
            let outcome = memory
                .with_executable_bytes(code, |code_bytes| {
                    jit.step_or_prepare_memory(&mut state, code_bytes)
                })
                .unwrap()
                .unwrap();
            match outcome {
                StepOutcome::CheckedModify(modify) => {
                    let mut raw = [0; 8];
                    assert!(
                        memory
                            .read(modify.address(), &mut raw[..modify.width()])
                            .is_err()
                    );
                }
                StepOutcome::CheckedWrite(write) => {
                    assert!(
                        memory
                            .write(
                                write.address(),
                                &write.value().to_le_bytes()[..write.width()]
                            )
                            .is_err()
                    );
                }
                _ => panic!("expected a checked access for {bytes:02x?}"),
            }
            assert_eq!(state, before, "{bytes:02x?}");
            memory
                .protect(
                    code,
                    PAGE_SIZE as u64,
                    Permissions {
                        read: true,
                        write: true,
                        execute: false,
                    },
                )
                .unwrap();
        }

        let mut state = ScalarState::new(0x1000);
        let before = state.clone();
        for bytes in [
            &[0xb4, 0x01][..],
            &[0x88, 0xe0],
            &[0xf3, 0x0f, 0xbc, 0xc1],
            &[0x40, 0x8a, 0x00],
            &[0x8a, 0x20],
            &[0xf0, 0x0f, 0xba, 0x28, 0x01],
            &[0x67, 0xff, 0x20],
            &[0x66, 0xff, 0xe0],
            &[0x40, 0xc9],
            &[0x66, 0x6a, 0x01],
        ] {
            assert!(!jit.step(&mut state, bytes).unwrap(), "{bytes:02x?}");
            assert!(
                matches!(
                    jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                    StepOutcome::Declined
                ),
                "{bytes:02x?}"
            );
            assert_eq!(state, before);
        }
    }

    fn paired_spaces(
        code: u64,
        bytes: &[u8],
    ) -> (
        adv_cpu_core::amd64::GuestAddressSpace,
        adv_cpu_core::amd64::GuestAddressSpace,
    ) {
        use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let make = || {
            let mut space = GuestAddressSpace::new(3);
            space.map_zeroed(code, 3 * PAGE_SIZE as u64, rw).unwrap();
            space.write(code, bytes).unwrap();
            space
                .protect(
                    code,
                    PAGE_SIZE as u64,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();
            space
        };
        (make(), make())
    }

    fn retire_one(
        jit: &mut RegisterJit,
        state: &mut ScalarState,
        memory: &mut adv_cpu_core::amd64::GuestAddressSpace,
    ) {
        let rip = state.rip;
        let native = memory
            .with_executable_bytes(rip, |bytes| jit.step(state, bytes))
            .unwrap()
            .unwrap();
        if !native {
            retire_memory(jit, state, memory, rip, &[]);
        }
    }

    // spec: A64A-AMD64-7 A64A-AMD64-15 A64A-AMD64-28 A64A-AMD64-30 A64A-AMD64-34
    #[test]
    fn gs_call_stack_wide_and_string_forms_match_scalar_state() {
        use adv_cpu_core::amd64::PAGE_SIZE;

        let code = 0x1_2345_0000;
        let data = code + PAGE_SIZE as u64;
        let stack = code + 2 * PAGE_SIZE as u64;
        let cases: &[(&[u8], bool)] = &[
            (&[0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00], false), // mov rax, [0x30]
            (
                &[0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00],
                true,
            ), // mov rax, gs:[0x30]
            (&[0x65, 0x48, 0x8b, 0x00], true),                          // mov rax, gs:[rax]
            (
                &[0x65, 0x48, 0x8d, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00],
                true,
            ), // lea rax, gs:[0x30]
            (&[0x48, 0x8d, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00], false), // lea rax, [0x30]
            (&[0xff, 0x10], false),                                     // call [rax]
            (&[0xff, 0x30], false),                                     // push [rax]
            (&[0x8f, 0x00], false),                                     // pop [rax]
            (&[0x8f, 0x04, 0x24], false),                               // pop [rsp]
            (&[0xff, 0x14, 0x24], false),                               // call [rsp]
            (&[0x48, 0xf7, 0x21], false),                               // mul qword [rcx]
            (&[0x48, 0xf7, 0x29], false),                               // imul qword [rcx]
            (&[0x48, 0xf7, 0x31], false),                               // div qword [rcx]
            (&[0x48, 0xf7, 0x39], false),                               // idiv qword [rcx]
            (&[0xf7, 0x21], false),                                     // mul dword [rcx]
            (&[0x66, 0xf7, 0x21], false),                               // mul word [rcx]
            (&[0xf6, 0x21], false),                                     // mul byte [rcx]
            (&[0x48, 0xf7, 0xf1], false),                               // div rcx
            (&[0x48, 0xf7, 0xf9], false),                               // idiv rcx
            (&[0x6b, 0x01, 0xfd], false),                               // imul eax, [rcx], -3
            (&[0x69, 0x01, 0x00, 0x00, 0x01, 0x00], false),             // imul eax, [rcx], 65536
            (&[0x48, 0x6b, 0x01, 0x07], false),                         // imul rax, [rcx], 7
            (&[0xa4], false),                                           // movsb
            (&[0xa5], false),                                           // movsd
            (&[0x48, 0xa5], false),                                     // movsq
            (&[0x66, 0xa5], false),                                     // movsw
            (&[0xaa], false),                                           // stosb
            (&[0xab], false),                                           // stosd
            (&[0xa6], false),                                           // cmpsb
            (&[0xae], false),                                           // scasb
            (&[0xf3, 0xa4], false),                                     // rep movsb
            (&[0xf3, 0xa6], false),                                     // repe cmpsb
            (&[0xf2, 0xae], false),                                     // repne scasb
            (&[0xac], false),                                           // lodsb
            (&[0xf3, 0xac], false),                                     // rep lodsb
            (&[0x65, 0xa4], true),                                      // movsb gs
            (&[0x65, 0xa6], true),                                      // cmpsb gs
            (&[0x0f, 0xc1, 0xc8], false),                               // xadd eax, ecx
            (&[0x48, 0x0f, 0xc1, 0xc8], false),                         // xadd rax, rcx
            (&[0x0f, 0xc0, 0xc8], false),                               // xadd al, cl
            (&[0x66, 0x0f, 0xc1, 0xc8], false),                         // xadd ax, cx
            (&[0x0f, 0xc1, 0xc0], false),                               // xadd eax, eax
            (&[0x0f, 0xc1, 0x01], false),                               // xadd [rcx], eax
            (&[0x48, 0x0f, 0xc1, 0x01], false),                         // xadd [rcx], rax
            (&[0x0f, 0xb1, 0xc8], false),                               // cmpxchg eax, ecx
            (&[0x48, 0x0f, 0xb1, 0xc8], false),                         // cmpxchg rax, rcx
            (&[0x0f, 0xb0, 0xc8], false),                               // cmpxchg al, cl
            (&[0x0f, 0xb1, 0x01], false),                               // cmpxchg [rcx], eax
            (&[0x66, 0xf7, 0xe1], false),                               // mul cx
            (&[0x66, 0xf7, 0xf1], false),                               // div cx
            (&[0xf6, 0xf1], false),                                     // div cl
            (&[0xf7, 0xf1], false),                                     // div ecx
        ];
        let mut jit = RegisterJit::new().unwrap();
        for (bytes, gs) in cases {
            let (mut native, mut reference) = paired_spaces(code, bytes);
            if bytes.starts_with(&[0x48, 0x8b, 0x04, 0x25]) {
                continue;
            }
            let mut state = ScalarState::new(code);
            state.regs[0] = if matches!(
                bytes,
                [0x48, 0xf7, 0xf1]
                    | [0x48, 0xf7, 0xf9]
                    | [0x66, 0xf7, 0xf1]
                    | [0xf6, 0xf1]
                    | [0xf7, 0xf1]
            ) {
                100
            } else {
                data + 0x40
            };
            state.regs[1] = if matches!(
                bytes,
                [0x48, 0xf7, 0xf1]
                    | [0x48, 0xf7, 0xf9]
                    | [0x66, 0xf7, 0xf1]
                    | [0xf6, 0xf1]
                    | [0xf7, 0xf1]
                    | [0x0f, 0xc1, 0xc8]
                    | [0x48, 0x0f, 0xc1, 0xc8]
                    | [0x0f, 0xc0, 0xc8]
                    | [0x66, 0x0f, 0xc1, 0xc8]
                    | [0x0f, 0xc1, 0xc0]
                    | [0x0f, 0xb1, 0xc8]
                    | [0x48, 0x0f, 0xb1, 0xc8]
                    | [0x0f, 0xb0, 0xc8]
                    | [0x66, 0xf7, 0xe1]
            ) {
                7
            } else if bytes.first() == Some(&0xf3) || bytes.first() == Some(&0xf2) {
                3
            } else {
                data + 0x28
            };
            state.regs[2] = 0;
            state.regs[4] = stack + 0x80;
            state.regs[6] = data + 0x20;
            state.regs[7] = data + 0x60;
            state.rflags = 0x202;
            state.xmm[0] = [0x5a; 16];
            state.mxcsr = 0x2041;
            if *gs {
                state.gs_base = data;
                if bytes == &[0x65, 0x48, 0x8b, 0x00] {
                    state.regs[0] = 0x40;
                }
                if matches!(bytes, [0x65, 0xa4] | [0x65, 0xa6]) {
                    state.regs[6] = 0x20;
                }
            }
            let target = code + 0x40;
            let dest_first = if matches!(
                bytes,
                [0xa4 | 0xa5 | 0xaa | 0xab]
                    | [0x48 | 0x65 | 0x66 | 0xf3, 0xa4 | 0xa5 | 0xaa | 0xab]
            ) {
                0xa5
            } else {
                1
            };
            for space in [&mut native, &mut reference] {
                space.write(data + 0x20, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
                space.write(data + 0x28, &7u64.to_le_bytes()).unwrap();
                space.write(data + 0x30, &data.to_le_bytes()).unwrap();
                space.write(data + 0x40, &target.to_le_bytes()).unwrap();
                space
                    .write(data + 0x60, &[dest_first, 2, 9, 4, 5, 6, 7, 8])
                    .unwrap();
                space.write(state.regs[4], &target.to_le_bytes()).unwrap();
                space
                    .write(state.regs[4] + 8, &(data + 0x70).to_le_bytes())
                    .unwrap();
            }
            let mut scalar = state.clone();
            retire_one(&mut jit, &mut state, &mut native);
            scalar.step(&mut reference).unwrap();
            assert_eq!(state, scalar, "state {bytes:02x?}");
            let mut left = [0; 32];
            let mut right = [0; 32];
            native.read(data + 0x20, &mut left).unwrap();
            reference.read(data + 0x20, &mut right).unwrap();
            assert_eq!(left, right, "data {bytes:02x?}");
            native.read(data + 0x60, &mut left[..8]).unwrap();
            reference.read(data + 0x60, &mut right[..8]).unwrap();
            assert_eq!(&left[..8], &right[..8], "string destination {bytes:02x?}");
            native.read(stack + 0x70, &mut left[..16]).unwrap();
            reference.read(stack + 0x70, &mut right[..16]).unwrap();
            assert_eq!(&left[..16], &right[..16], "stack {bytes:02x?}");
        }

        // Direction flag walks string pointers backward, and a zero repeat count skips memory.
        for (bytes, flags, rcx) in [
            (&[0xa4][..], 0x602, 1),
            (&[0xf3, 0xa4][..], 0x202, 0),
            (&[0xf3, 0xa6][..], 0x202, 2),
        ] {
            let (mut native, mut reference) = paired_spaces(code, bytes);
            let mut state = ScalarState::new(code);
            state.regs[1] = rcx;
            state.regs[6] = data + 0x24;
            state.regs[7] = data + 0x64;
            state.rflags = flags;
            for space in [&mut native, &mut reference] {
                space.write(data + 0x20, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
                space.write(data + 0x60, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
            }
            let mut scalar = state.clone();
            retire_one(&mut jit, &mut state, &mut native);
            scalar.step(&mut reference).unwrap();
            assert_eq!(state, scalar, "string edge {bytes:02x?}");
        }

        // A matching CMPXCHG writes the source and leaves the accumulator.
        {
            let bytes = [0x0f, 0xb1, 0x11]; // cmpxchg [rcx], edx
            let (mut native, mut reference) = paired_spaces(code, &bytes);
            let mut state = ScalarState::new(code);
            state.regs[0] = 7;
            state.regs[1] = data + 0x28;
            state.regs[2] = 9;
            for space in [&mut native, &mut reference] {
                space.write(data + 0x28, &7u64.to_le_bytes()).unwrap();
            }
            let mut scalar = state.clone();
            retire_one(&mut jit, &mut state, &mut native);
            scalar.step(&mut reference).unwrap();
            assert_eq!(state, scalar);
            assert_eq!(state.regs[0], 7);
            let mut left = [0; 4];
            let mut right = [0; 4];
            native.read(data + 0x28, &mut left).unwrap();
            reference.read(data + 0x28, &mut right).unwrap();
            assert_eq!(left, right);
            assert_eq!(u32::from_le_bytes(left), 9);
        }

        for (eax, edx, memory) in [(7u64, 0u64, 7u64), (1, 0, 7)] {
            let bytes = [0x0f, 0xc7, 0x09];
            let (mut native, mut reference) = paired_spaces(code, &bytes);
            let mut state = ScalarState::new(code);
            state.regs[0] = eax;
            state.regs[1] = data + 0x28;
            state.regs[2] = edx;
            state.regs[3] = 3;
            state.regs[4] = 4;
            for space in [&mut native, &mut reference] {
                space.write(data + 0x28, &memory.to_le_bytes()).unwrap();
            }
            let mut scalar = state.clone();
            retire_one(&mut jit, &mut state, &mut native);
            scalar.step(&mut reference).unwrap();
            assert_eq!(state, scalar, "cmpxchg8b eax {eax} memory {memory}");
        }

        // A fault on the second string access leaves registers and pointers unchanged.
        {
            let bytes = [0xa6];
            let (mut native, mut reference) = paired_spaces(code, &bytes);
            let mut state = ScalarState::new(code);
            state.regs[6] = data + 0x20;
            state.regs[7] = code + 3 * PAGE_SIZE as u64;
            native.write(data + 0x20, &[1]).unwrap();
            reference.write(data + 0x20, &[1]).unwrap();
            let before = state.clone();
            let mut scalar = state.clone();
            let outcome = native
                .with_executable_bytes(code, |image| jit.step_or_prepare_memory(&mut state, image))
                .unwrap()
                .unwrap();
            let StepOutcome::CheckedRead(read) = outcome else {
                panic!("cmpsb starts with a source read")
            };
            let mut raw = [0; 8];
            native
                .read(read.address(), &mut raw[..read.width()])
                .unwrap();
            let ReadFollow::Read(next) = read.finish(&mut state, u64::from_le_bytes(raw)).unwrap()
            else {
                panic!("cmpsb continues with the destination read")
            };
            assert!(
                native
                    .read(next.address(), &mut raw[..next.width()])
                    .is_err()
            );
            assert_eq!(state, before);
            assert!(scalar.step(&mut reference).is_err());
            assert_eq!(scalar, before);
        }

        // Divide errors and a noncanonical memory target leave the pre-step state.
        for bytes in [
            &[0x48, 0xf7, 0xf1][..],
            &[0x48, 0xf7, 0x31][..],
            &[0xff, 0x10][..],
        ] {
            let (mut native, mut reference) = paired_spaces(code, bytes);
            let mut state = ScalarState::new(code);
            state.regs[0] = data;
            state.regs[1] = if bytes == [0x48, 0xf7, 0xf1] {
                0
            } else {
                data + 8
            };
            state.regs[2] = 0;
            native.write(data + 8, &0u64.to_le_bytes()).unwrap();
            reference.write(data + 8, &0u64.to_le_bytes()).unwrap();
            native
                .write(data, &0x0000_8000_0000_0000u64.to_le_bytes())
                .unwrap();
            reference
                .write(data, &0x0000_8000_0000_0000u64.to_le_bytes())
                .unwrap();
            let before = state.clone();
            let native_err = native
                .with_executable_bytes(code, |image| {
                    if bytes[0] == 0x48 && bytes[2] == 0xf1 {
                        jit.step(&mut state, image).map(|_| ())
                    } else {
                        let outcome = jit.step_or_prepare_memory(&mut state, image)?;
                        match outcome {
                            StepOutcome::CheckedRead(read) => {
                                let mut raw = [0; 8];
                                native
                                    .read(read.address(), &mut raw[..read.width()])
                                    .unwrap();
                                read.finish(&mut state, u64::from_le_bytes(raw))
                                    .map(|_| ())
                                    .map_err(|error| format!("{error:?}"))
                            }
                            _ => panic!("expected a checked read"),
                        }
                    }
                })
                .unwrap();
            assert!(native_err.is_err(), "{bytes:02x?}");
            assert_eq!(state, before, "{bytes:02x?}");
            assert!(scalar_step_fails(
                &mut before.clone(),
                &mut reference,
                bytes
            ));
        }

        let mut state = ScalarState::new(code);
        state.regs[0] = data;
        let before = state.clone();
        assert!(matches!(
            jit.step_or_prepare_memory(&mut state, &[0x65, 0x48, 0x8b, 0x00])
                .unwrap(),
            StepOutcome::Declined
        ));
        assert_eq!(state, before);
        assert!(
            jit.step(
                &mut state,
                &[0x65, 0x48, 0x8d, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00]
            )
            .unwrap()
        );
        assert_eq!(state.regs[0], 0x30);
        let before = state.clone();
        for bytes in [
            &[0x64, 0x48, 0x8b, 0x00][..],
            &[0x67, 0x65, 0x48, 0x8b, 0x00],
            &[0x40, 0xf7, 0xf1],
            &[0x66, 0xff, 0x10],
        ] {
            assert!(matches!(
                jit.step_or_prepare_memory(&mut state, bytes).unwrap(),
                StepOutcome::Declined
            ));
            assert_eq!(state, before);
        }
    }

    fn scalar_step_fails(
        state: &mut ScalarState,
        memory: &mut adv_cpu_core::amd64::GuestAddressSpace,
        _bytes: &[u8],
    ) -> bool {
        state.step(memory).is_err()
    }
}
