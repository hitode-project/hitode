//! Bounded AMD64 scalar and legacy SSE execution, separate from the i386 interpreter.
//!
//! Guest memory transfers use the sparse page store. This slice has no
//! exception delivery or Windows process ownership.
//! Wine64 setjmp and `RtlCaptureContext` save the x87 control word,
//! `FXSAVE` image and segment selectors; those forms restore from the same
//! AMD64 state.
use iced_x86::{
    Code, Decoder, DecoderError, DecoderOptions, Instruction, Mnemonic, OpKind, Register,
};

pub mod backend;
mod memory;
mod simd;
mod tier0;
pub use backend::*;
#[cfg(unix)]
pub use memory::NativeAperture;
pub use memory::{
    Access, GuestAddressSpace, MemoryError, NativeTlb, PAGE_SIZE, Permissions, TLB_BITS,
};
use tier0::Operation;
pub use tier0::Tier0;
pub use {GuestAddressSpace as SparseMemory, ScalarState as Amd64State};

/// DAZ and FTZ are both supported.
const MXCSR_MASK: u32 = 0xffff;

fn x87_control_word(raw: u16) -> u16 {
    (raw & crate::ArchitecturalState::WRITABLE_X87_CONTROL) | 0x40
}

/// AMD64 state for the checked instruction step, not an NT thread context.
#[repr(C, align(16))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScalarState {
    /// Encoding order: RAX, RCX, RDX, RBX, RSP, RBP, RSI, RDI, R8 through R15.
    pub regs: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32,
    /// x87 control word. `FNINIT` restores `0x037F`.
    pub x87_control: u16,
    /// x87 status word.
    pub x87_status: u16,
    /// Visible selectors. Win64 starts with CS `0x33`, FS `0x53` and `0x2B` elsewhere.
    pub cs: u16,
    pub ds: u16,
    pub es: u16,
    pub fs: u16,
    pub gs: u16,
    pub ss: u16,
    /// Linear segment bases. Zero denotes an ordinary flat segment.
    pub gs_base: u64,
    pub fs_base: u64,
    /// 1 GHz guest reference counter returned by `RDTSC`.
    pub tsc: crate::timestamp::Counter,
    // Keep the JIT-visible prefix stable. TOP lives in x87_status.
    pub x87_regs: [crate::X87Register; 8],
    pub x87_tag: u16,
    pub abi: GuestAbi,
    pub x87_fop: u16,
    pub x87_fip: u64,
    pub x87_fdp: u64,
}

/// Predecoded legacy SIMD operation for translated value exits. The exact
/// path shares operand checks and sticky exception ordering with scalar steps.
pub struct SimdValue {
    insn: Instruction,
    op: simd::Op,
}

impl SimdValue {
    pub fn decode(insn: &Instruction) -> Option<Self> {
        Some(Self {
            insn: *insn,
            op: simd::Op::decode(insn.code())?,
        })
    }

    pub fn execute(
        &self,
        state: &mut Amd64State,
        space: &mut SparseMemory,
    ) -> Result<(), ScalarStepError> {
        self.op.execute(state, &self.insn, Some(space))?;
        state.rip = self.insn.next_ip();
        Ok(())
    }
}

/// Legacy state operations that require the canonical x87 or selector
/// image. The native owner supplies the watched opcode bytes for FOP.
pub enum LegacyValue {
    X87(Instruction, crate::floating::ValueInstruction, Option<u16>),
    Fx(Instruction),
    Segment(Instruction),
    Emms(u64),
}

impl LegacyValue {
    pub fn supports(i: &Instruction) -> bool {
        matches!(
            i.mnemonic(),
            Mnemonic::Emms
                | Mnemonic::Fxsave
                | Mnemonic::Fxsave64
                | Mnemonic::Fxrstor
                | Mnemonic::Fxrstor64
        ) || (i.mnemonic() == Mnemonic::Mov
            && (is_segment(i.op0_register()) || is_segment(i.op1_register())))
            || crate::floating::ValueInstruction::amd64_x87(i).is_some()
    }

    pub fn decode(i: &Instruction, bytes: &[u8]) -> Option<Self> {
        Some(match i.mnemonic() {
            Mnemonic::Emms => Self::Emms(i.next_ip()),
            Mnemonic::Fxsave | Mnemonic::Fxsave64 | Mnemonic::Fxrstor | Mnemonic::Fxrstor64 => {
                Self::Fx(*i)
            }
            Mnemonic::Mov if is_segment(i.op0_register()) || is_segment(i.op1_register()) => {
                Self::Segment(*i)
            }
            _ => {
                if let Operation::X87(value, fop) = Operation::decode(i, bytes) {
                    Self::X87(*i, value, fop)
                } else {
                    return None;
                }
            }
        })
    }

    pub fn execute(
        &self,
        state: &mut Amd64State,
        space: &mut SparseMemory,
    ) -> Result<(), ScalarStepError> {
        match self {
            Self::X87(i, value, fop) => {
                state.execute_x87(i, *value, *fop, Some(space))?;
            }
            Self::Fx(i) => {
                state.execute_fx(i, Some(space))?;
            }
            Self::Segment(i) => {
                state.execute_sreg_mov(i, Some(space))?;
            }
            Self::Emms(next) => {
                state.x87_tag = 0xffff;
                state.rip = *next;
            }
        }
        Ok(())
    }
}

/// A reported return has already committed RIP and popped its stack slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarStep {
    Advanced,
    Returned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarStepError {
    Fetch(MemoryError),
    Read(MemoryError),
    Write(MemoryError),
    NonCanonicalTarget(u64),
    MisalignedSimd(u64),
    SimdException,
    X87Exception,
    DivideError,
    IntegerOverflow,
    GeneralProtection,
    Incomplete,
    InvalidEncoding,
    Unsupported(Code),
}

impl ScalarState {
    pub const fn new(rip: u64) -> Self {
        Self {
            regs: [0; 16],
            rip,
            rflags: 2,
            xmm: [[0; 16]; 16],
            mxcsr: 0x1f80,
            x87_control: 0x037f,
            x87_status: 0,
            cs: 0x33,
            ds: 0x2b,
            es: 0x2b,
            fs: 0x53,
            gs: 0x2b,
            ss: 0x2b,
            gs_base: 0,
            fs_base: 0,
            tsc: crate::timestamp::Counter::new(),
            x87_regs: [crate::X87Register([0; 10]); 8],
            x87_tag: 0xffff,
            abi: GuestAbi::MsX64,
            x87_fop: 0,
            x87_fip: 0,
            x87_fdp: 0,
        }
    }

    /// Step from executable guest memory, retaining RIP on failure.
    pub fn step(&mut self, space: &mut GuestAddressSpace) -> Result<ScalarStep, ScalarStepError> {
        let insn = fetch_decode(self.rip, space)?;
        self.execute(&insn, Some(space))
    }

    /// Decode and commit one instruction with no guest memory access.
    pub fn step_scalar(&mut self, bytes: &[u8]) -> Result<ScalarStep, ScalarStepError> {
        self.execute(&decode(self.rip, bytes)?, None)
    }

    fn execute(
        &mut self,
        decoded: &Decoded,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let insn = &decoded.insn;
        let step = self.execute_operation(insn, decoded.operation, space)?;
        // An unfinished REP element is a restart point, not retirement.
        if self.rip != insn.ip() || !insn.is_string_instruction() {
            self.rflags &= !RF;
        }
        Ok(step)
    }

    fn execute_operation(
        &mut self,
        insn: &Instruction,
        operation: Operation,
        mut space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use Mnemonic as M;
        let unsupported = ScalarStepError::Unsupported(insn.code());
        if insn.has_lock_prefix() && !is_lockable(insn) {
            return Err(unsupported);
        }
        if matches!(
            insn.code(),
            Code::Nopw
                | Code::Nopd
                | Code::Nopq
                | Code::Nop_rm16
                | Code::Nop_rm32
                | Code::Nop_rm64
                | Code::Pause
                | Code::Mfence
                | Code::Lfence
                | Code::Sfence
                | Code::Endbr64
                | Code::Endbr32
                // Prefetch hints never change guest state and do not fault
                // on their address operand.
                | Code::Prefetcht0_m8
                | Code::Prefetcht1_m8
                | Code::Prefetcht2_m8
                | Code::Prefetchw_m8 | Code::Prefetchnta_m8
        ) {
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        if insn.mnemonic() == M::Cpuid {
            return self.execute_cpuid(insn);
        }
        if insn.mnemonic() == M::Rdtsc {
            return self.execute_rdtsc(insn);
        }
        if matches!(insn.code(), Code::Cmpxchg8b_m64 | Code::Cmpxchg16b_m128) {
            return self.execute_cmpxchg_wide(insn, space);
        }
        if self.flag_control(insn) {
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        if let Operation::Simd(op) = operation {
            op.execute(self, insn, space)?;
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        if insn.mnemonic() == M::Emms {
            self.x87_tag = 0xffff;
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        if matches!(
            insn.mnemonic(),
            M::Fxsave | M::Fxsave64 | M::Fxrstor | M::Fxrstor64
        ) {
            return self.execute_fx(insn, space);
        }
        if let Operation::X87(value, fop) = operation {
            return self.execute_x87(insn, value, fop, space);
        }
        if insn.mnemonic() == M::Mov
            && (is_segment(insn.op0_register()) || is_segment(insn.op1_register()))
        {
            return self.execute_sreg_mov(insn, space);
        }
        if let Some(result) = self.execute_string(insn, space.as_deref_mut()) {
            return result;
        }
        if matches!(insn.mnemonic(), M::Call | M::Ret | M::Jmp)
            || jcc_condition(insn.mnemonic()).is_some()
        {
            return self.control(insn, space);
        }
        if matches!(
            insn.mnemonic(),
            M::Push | M::Pop | M::Leave | M::Pushfq | M::Popfq | M::Pushf | M::Popf
        ) {
            return self.stack(insn, space);
        }
        if self.sign_extend_accumulator(insn) {
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        if matches!(
            insn.mnemonic(),
            M::Andn | M::Bextr | M::Blsi | M::Blsmsk | M::Blsr
        ) {
            return self.execute_bmi1(insn, space.as_deref());
        }
        if insn.op_count() == 1 {
            return self.execute_unary(insn, space);
        }
        if insn.op_count() == 3 {
            if matches!(insn.mnemonic(), M::Shld | M::Shrd) {
                return self.execute_double_shift(insn, space);
            }
            if insn.mnemonic() != M::Imul {
                return Err(unsupported);
            }
            let dst = self.place(insn, 0)?;
            if !matches!(dst, Place::Register(_)) || dst.width() == 1 {
                return Err(unsupported);
            }
            let left = self.source(insn, 1, space.as_deref())?;
            let right = self.source(insn, 2, space.as_deref())?;
            let (value, flags) = signed_multiply(left, right, dst.width(), self.rflags);
            dst.write(self, None, value, unsupported)?;
            self.rflags = flags;
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        if insn.op_count() != 2 {
            return Err(unsupported);
        }
        if insn.mnemonic() == M::Xchg {
            return self.execute_xchg(insn, space);
        }
        if insn.mnemonic() == M::Xadd {
            return self.execute_xadd(insn, space);
        }
        if insn.mnemonic() == M::Cmpxchg {
            return self.execute_cmpxchg(insn, space);
        }
        if matches!(insn.mnemonic(), M::Bt | M::Bts | M::Btr | M::Btc) {
            return self.execute_bit_test(insn, space);
        }
        if matches!(insn.mnemonic(), M::Bsf | M::Bsr | M::Tzcnt | M::Lzcnt) {
            return self.execute_bit_scan(insn, space.as_deref());
        }
        if insn.mnemonic() == M::Popcnt {
            return self.execute_popcnt(insn, space.as_deref());
        }
        if insn.mnemonic() == M::Crc32 {
            return self.execute_crc32(insn, space.as_deref());
        }
        let dst = self.place(insn, 0)?;
        let (value, flags) = match insn.mnemonic() {
            M::Lea if matches!(dst, Place::Register(_)) && insn.op1_kind() == OpKind::Memory => {
                (Some(self.address(insn, 1, false)?), self.rflags)
            }
            M::Mov => (Some(self.source(insn, 1, space.as_deref())?), self.rflags),
            // MOVNTI is an ordinary store with a non-temporal hint; the
            // hint has no guest-visible effect beyond the stored bytes.
            M::Movnti if matches!(dst, Place::Memory(..)) => {
                (Some(self.source(insn, 1, space.as_deref())?), self.rflags)
            }
            M::Movzx if matches!(dst, Place::Register(_)) => {
                let src = self.place(insn, 1)?;
                if src.width() >= dst.width() {
                    return Err(unsupported);
                }
                (
                    Some(src.read(self, space.as_deref(), unsupported)?),
                    self.rflags,
                )
            }
            M::Movsx if matches!(dst, Place::Register(_)) => {
                let src = self.place(insn, 1)?;
                if src.width() >= dst.width() {
                    return Err(unsupported);
                }
                let raw = src.read(self, space.as_deref(), unsupported)?;
                (Some(sign_extend_bits(raw, src.width())), self.rflags)
            }
            M::Movsxd if insn.code() == Code::Movsxd_r64_rm32 => {
                let low = self.source(insn, 1, space.as_deref())? as i32;
                (Some(i64::from(low) as u64), self.rflags)
            }
            op if cmov_condition(op).is_some() => {
                if !matches!(dst, Place::Register(_)) || dst.width() == 1 {
                    return Err(unsupported);
                }
                // Architectural CMOVcc checks memory operands even when the condition is false.
                let src = self.source(insn, 1, space.as_deref())?;
                let take = eval_condition(cmov_condition(op).unwrap(), self.rflags);
                // For a 32-bit destination, a false condition retains the dword but still clears the upper half.
                let value = if take {
                    src
                } else {
                    dst.read(self, None, unsupported)?
                };
                (Some(value), self.rflags)
            }
            M::Imul if matches!(dst, Place::Register(_)) && dst.width() > 1 => {
                let left = dst.read(self, None, unsupported)?;
                let right = self.source(insn, 1, space.as_deref())?;
                let (value, flags) = signed_multiply(left, right, dst.width(), self.rflags);
                (Some(value), flags)
            }
            M::Test => {
                let left = dst.read(self, space.as_deref(), unsupported)?;
                let right = self.source(insn, 1, space.as_deref())?;
                let (_, flags) = arithmetic(M::And, left, right, dst.width(), self.rflags);
                (None, flags)
            }
            op @ (M::Add | M::Adc | M::Sub | M::Sbb | M::And | M::Or | M::Xor | M::Cmp) => {
                let width = dst.width();
                let left = dst.read(self, space.as_deref(), unsupported)?;
                let right = self.source(insn, 1, space.as_deref())?;
                let (value, flags) = arithmetic(op, left, right, width, self.rflags);
                ((op != M::Cmp).then_some(value), flags)
            }
            op @ (M::Shl | M::Shr | M::Sar | M::Rol | M::Ror | M::Rcl | M::Rcr) => {
                let width = dst.width();
                let left = dst.read(self, space.as_deref(), unsupported)?;
                let count = self.source(insn, 1, space.as_deref())?;
                let (value, flags) = shift_rotate(op, left, count, width, self.rflags);
                (Some(value), flags)
            }
            _ => return Err(unsupported),
        };
        if let Some(value) = value {
            dst.write(self, space, value, unsupported)?;
        }
        self.rflags = flags;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn sign_extend_accumulator(&mut self, insn: &Instruction) -> bool {
        match insn.code() {
            Code::Cbw => {
                let extended = i16::from(self.regs[0] as i8) as u16 as u64;
                self.regs[0] = (self.regs[0] & !0xffff) | extended;
                true
            }
            Code::Cwde => {
                self.regs[0] = i32::from(self.regs[0] as i16) as u32 as u64;
                true
            }
            Code::Cdqe => {
                self.regs[0] = i64::from(self.regs[0] as i32) as u64;
                true
            }
            Code::Cwd => {
                let fill = if (self.regs[0] as i16) < 0 { 0xffff } else { 0 };
                self.regs[2] = (self.regs[2] & !0xffff) | fill;
                true
            }
            Code::Cdq => {
                self.regs[2] = if (self.regs[0] as i32) < 0 {
                    0xffff_ffff
                } else {
                    0
                };
                true
            }
            Code::Cqo => {
                self.regs[2] = if (self.regs[0] as i64) < 0 {
                    u64::MAX
                } else {
                    0
                };
                true
            }
            _ => false,
        }
    }

    fn execute_cpuid(&mut self, insn: &Instruction) -> Result<ScalarStep, ScalarStepError> {
        let [eax, ebx, ecx, edx] =
            crate::cpu_profile::cpuid_amd64(self.regs[0] as u32, self.regs[1] as u32);
        self.regs[0] = u64::from(eax);
        self.regs[3] = u64::from(ebx);
        self.regs[1] = u64::from(ecx);
        self.regs[2] = u64::from(edx);
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_rdtsc(&mut self, insn: &Instruction) -> Result<ScalarStep, ScalarStepError> {
        let stamp = self.tsc.read(None);
        self.regs[0] = stamp & 0xffff_ffff;
        self.regs[2] = stamp >> 32;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn flag_control(&mut self, insn: &Instruction) -> bool {
        match insn.code() {
            Code::Cld => self.rflags &= !DF,
            Code::Std => self.rflags |= DF,
            Code::Clc => self.rflags &= !CF,
            Code::Stc => self.rflags |= CF,
            Code::Cmc => self.rflags ^= CF,
            Code::Lahf => {
                let ah = ((self.rflags & (SF | ZF | AF | PF | CF)) | 0x02) as u8;
                self.regs[0] = (self.regs[0] & !0xff00) | (u64::from(ah) << 8);
            }
            Code::Sahf => {
                let ah = self.regs[0] >> 8;
                self.rflags =
                    (self.rflags & !(SF | ZF | AF | PF | CF)) | (ah & (SF | ZF | AF | PF | CF));
            }
            _ => return false,
        }
        true
    }

    fn execute_unary(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use Mnemonic as M;
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        if let Some(cond) = setcc_condition(insn.mnemonic()) {
            if dst.width() != 1 {
                return Err(unsupported);
            }
            let value = u64::from(eval_condition(cond, self.rflags));
            dst.write(self, space, value, unsupported)?;
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        let width = dst.width();
        if matches!(insn.mnemonic(), M::Mul | M::Imul | M::Div | M::Idiv) {
            let src = dst.read(self, space.as_deref(), unsupported)?;
            match insn.mnemonic() {
                M::Mul => self.execute_mul_unsigned(src, width),
                M::Imul => self.execute_mul_signed(src, width),
                M::Div => self.execute_div_unsigned(src, width)?,
                M::Idiv => self.execute_div_signed(src, width)?,
                _ => unreachable!(),
            }
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        let (value, flags) = match insn.mnemonic() {
            M::Inc => {
                let left = dst.read(self, space.as_deref(), unsupported)?;
                let (value, flags) = arithmetic(M::Add, left, 1, width, self.rflags);
                (value, flags_with(flags, CF, self.rflags & CF))
            }
            M::Dec => {
                let left = dst.read(self, space.as_deref(), unsupported)?;
                let (value, flags) = arithmetic(M::Sub, left, 1, width, self.rflags);
                (value, flags_with(flags, CF, self.rflags & CF))
            }
            M::Neg => {
                let right = dst.read(self, space.as_deref(), unsupported)?;
                arithmetic(M::Sub, 0, right, width, self.rflags)
            }
            M::Not => {
                let left = dst.read(self, space.as_deref(), unsupported)?;
                ((!left) & mask(width), self.rflags)
            }
            M::Bswap if matches!(dst, Place::Register(_)) => {
                let left = dst.read(self, None, unsupported)?;
                let swapped = match width {
                    2 => 0,
                    4 => u64::from((left as u32).swap_bytes()),
                    8 => left.swap_bytes(),
                    _ => return Err(unsupported),
                };
                (swapped, self.rflags)
            }
            _ => return Err(unsupported),
        };
        dst.write(self, space, value, unsupported)?;
        self.rflags = flags;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_mul_unsigned(&mut self, src: u64, width: usize) {
        let overflow = match width {
            1 => {
                let prod = u16::from(self.regs[0] as u8) * u16::from(src as u8);
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(prod);
                (prod >> 8) != 0
            }
            2 => {
                let prod = u32::from(self.regs[0] as u16) * u32::from(src as u16);
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(prod as u16);
                self.regs[2] = (self.regs[2] & !0xffff) | u64::from((prod >> 16) as u16);
                (prod >> 16) != 0
            }
            4 => {
                let prod = u64::from(self.regs[0] as u32) * u64::from(src as u32);
                self.regs[0] = u64::from(prod as u32);
                self.regs[2] = u64::from((prod >> 32) as u32);
                (prod >> 32) != 0
            }
            8 => {
                let prod = u128::from(self.regs[0]) * u128::from(src);
                self.regs[0] = prod as u64;
                self.regs[2] = (prod >> 64) as u64;
                (prod >> 64) != 0
            }
            _ => unreachable!("MUL operand width"),
        };
        self.rflags = flags_with(self.rflags, CF | OF, flag(overflow, CF | OF));
    }

    fn execute_mul_signed(&mut self, src: u64, width: usize) {
        let overflow = match width {
            1 => {
                let prod = i16::from(self.regs[0] as i8) * i16::from(src as i8);
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(prod as u16);
                prod != i16::from(prod as i8)
            }
            2 => {
                let prod = i32::from(self.regs[0] as i16) * i32::from(src as i16);
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(prod as u16);
                self.regs[2] = (self.regs[2] & !0xffff) | u64::from((prod >> 16) as u16);
                prod != i32::from(prod as i16)
            }
            4 => {
                let prod = i64::from(self.regs[0] as i32) * i64::from(src as i32);
                self.regs[0] = u64::from(prod as u32);
                self.regs[2] = u64::from((prod >> 32) as u32);
                prod != i64::from(prod as i32)
            }
            8 => {
                let prod = i128::from(self.regs[0] as i64) * i128::from(src as i64);
                self.regs[0] = prod as u64;
                self.regs[2] = (prod >> 64) as u64;
                prod != i128::from(prod as i64)
            }
            _ => unreachable!("IMUL operand width"),
        };
        self.rflags = flags_with(self.rflags, CF | OF, flag(overflow, CF | OF));
    }

    fn execute_div_unsigned(&mut self, src: u64, width: usize) -> Result<(), ScalarStepError> {
        match width {
            1 => {
                let divisor = u16::from(src as u8);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let dividend = self.regs[0] as u16;
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q > u16::from(u8::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(q) | (u64::from(r) << 8);
            }
            2 => {
                let divisor = u32::from(src as u16);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let dividend =
                    (u32::from(self.regs[2] as u16) << 16) | u32::from(self.regs[0] as u16);
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q > u32::from(u16::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(q as u16);
                self.regs[2] = (self.regs[2] & !0xffff) | u64::from(r as u16);
            }
            4 => {
                let divisor = u64::from(src as u32);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let dividend =
                    (u64::from(self.regs[2] as u32) << 32) | u64::from(self.regs[0] as u32);
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q > u64::from(u32::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = q;
                self.regs[2] = r;
            }
            8 => {
                let divisor = u128::from(src);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let dividend = (u128::from(self.regs[2]) << 64) | u128::from(self.regs[0]);
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q > u128::from(u64::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = q as u64;
                self.regs[2] = r as u64;
            }
            _ => unreachable!("DIV operand width"),
        }
        Ok(())
    }

    fn execute_div_signed(&mut self, src: u64, width: usize) -> Result<(), ScalarStepError> {
        match width {
            1 => {
                let divisor = i32::from(src as i8);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let dividend = i32::from(self.regs[0] as i16);
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q < i32::from(i8::MIN) || q > i32::from(i8::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                let al = u64::from((q as i8) as u8);
                let ah = u64::from((r as i8) as u8);
                self.regs[0] = (self.regs[0] & !0xffff) | al | (ah << 8);
            }
            2 => {
                let divisor = i64::from(src as i16);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let raw = (u32::from(self.regs[2] as u16) << 16) | u32::from(self.regs[0] as u16);
                let dividend = i64::from(raw as i32);
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q < i64::from(i16::MIN) || q > i64::from(i16::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = (self.regs[0] & !0xffff) | u64::from(q as i16 as u16);
                self.regs[2] = (self.regs[2] & !0xffff) | u64::from(r as i16 as u16);
            }
            4 => {
                let divisor = i128::from(src as i32);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let raw = (u64::from(self.regs[2] as u32) << 32) | u64::from(self.regs[0] as u32);
                let dividend = i128::from(raw as i64);
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q < i128::from(i32::MIN) || q > i128::from(i32::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = u64::from(q as i32 as u32);
                self.regs[2] = u64::from(r as i32 as u32);
            }
            8 => {
                let divisor = i128::from(src as i64);
                if divisor == 0 {
                    return Err(ScalarStepError::DivideError);
                }
                let raw = (u128::from(self.regs[2]) << 64) | u128::from(self.regs[0]);
                let dividend = raw as i128;
                if dividend == i128::MIN && divisor == -1 {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                let q = dividend / divisor;
                let r = dividend % divisor;
                if q < i128::from(i64::MIN) || q > i128::from(i64::MAX) {
                    return Err(ScalarStepError::IntegerOverflow);
                }
                self.regs[0] = q as i64 as u64;
                self.regs[2] = r as i64 as u64;
            }
            _ => unreachable!("IDIV operand width"),
        }
        Ok(())
    }

    fn execute_bit_test(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use Mnemonic as M;
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        let width = dst.width();
        if width == 1 {
            return Err(unsupported);
        }
        let bits = 8 * width;
        let raw_offset = self.source(insn, 1, space.as_deref())?;
        let is_imm = matches!(insn.op1_kind(), OpKind::Immediate8);
        let (target_place, bit) = match dst {
            Place::Register(reg) => (Place::Register(reg), (raw_offset as usize) % bits),
            Place::Memory(base, w) if is_imm => {
                (Place::Memory(base, w), (raw_offset as usize) % bits)
            }
            Place::Memory(base, w) => {
                let signed_off = sign_extend_bits(raw_offset, width) as i64;
                let word_index = signed_off.div_euclid(bits as i64);
                let bit = signed_off.rem_euclid(bits as i64) as usize;
                let byte_delta = i128::from(word_index) * (w as i128);
                let addr = (base as i128).wrapping_add(byte_delta) as u64;
                (Place::Memory(addr, w), bit)
            }
        };
        let val = target_place.read(self, space.as_deref(), unsupported)?;
        let cf = (val >> bit) & 1;
        let next_val = match insn.mnemonic() {
            M::Bt => None,
            M::Bts => Some(val | (1u64 << bit)),
            M::Btr => Some(val & !(1u64 << bit)),
            M::Btc => Some(val ^ (1u64 << bit)),
            _ => unreachable!(),
        };
        if let Some(updated) = next_val {
            target_place.write(self, space, updated, unsupported)?;
        }
        self.rflags = flags_with(self.rflags, CF, cf);
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_bmi1(
        &mut self,
        insn: &Instruction,
        space: Option<&GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use Mnemonic as M;
        let dst = self.place(insn, 0)?;
        let width = dst.width();
        let src = self.source(insn, 1, space)? & mask(width);
        let (value, carry) = match insn.mnemonic() {
            M::Andn => (!src & self.source(insn, 2, space)?, false),
            M::Bextr => {
                let control = self.source(insn, 2, space)?;
                let start = (control & 255) as u32;
                let len = ((control >> 8) & 255).min(64) as u32;
                let field = src.checked_shr(start).unwrap_or(0);
                (
                    field & 1u64.checked_shl(len).unwrap_or(0).wrapping_sub(1),
                    false,
                )
            }
            M::Blsi => (src & src.wrapping_neg(), src != 0),
            M::Blsmsk => (src ^ src.wrapping_sub(1), src == 0),
            M::Blsr => (src & src.wrapping_sub(1), src == 0),
            _ => unreachable!(),
        };
        let value = value & mask(width);
        let mut flags = u64::from(carry);
        if value == 0 {
            flags |= ZF;
        }
        if value & (1 << (width * 8 - 1)) != 0 {
            flags |= SF;
        }
        dst.write(self, None, value, ScalarStepError::Unsupported(insn.code()))?;
        self.rflags = flags_with(self.rflags, CF | OF | SF | ZF, flags);
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_bit_scan(
        &mut self,
        insn: &Instruction,
        space: Option<&GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        let width = dst.width();
        if !matches!(dst, Place::Register(_)) || width == 1 {
            return Err(unsupported);
        }
        let bits = width as u32 * 8;
        let src = self.source(insn, 1, space)? & mask(width);
        match insn.mnemonic() {
            Mnemonic::Tzcnt => {
                let idx = if src == 0 {
                    u64::from(bits)
                } else {
                    u64::from(src.trailing_zeros())
                };
                dst.write(self, None, idx, unsupported)?;
                let mut flags = 0;
                if src == 0 {
                    flags |= CF;
                } else if idx == 0 {
                    flags |= ZF;
                }
                self.rflags = flags_with(self.rflags, CF | ZF, flags);
            }
            Mnemonic::Lzcnt => {
                // Leading zeros within the operand width. A zero source shifts
                // to zero in u64, so leading_zeros would report 64 — clamp it.
                let idx = if src == 0 {
                    u64::from(bits)
                } else {
                    u64::from((src << (64 - bits)).leading_zeros())
                };
                dst.write(self, None, idx, unsupported)?;
                let mut flags = 0;
                if src == 0 {
                    flags |= CF;
                }
                if idx == 0 {
                    flags |= ZF;
                }
                self.rflags = flags_with(self.rflags, CF | ZF, flags);
            }
            _ if src == 0 => {
                self.rflags = flags_with(self.rflags, ZF, ZF);
            }
            _ => {
                let idx = if insn.mnemonic() == Mnemonic::Bsf {
                    u64::from(src.trailing_zeros())
                } else {
                    u64::from(bits - 1 - (src << (64 - bits)).leading_zeros())
                };
                dst.write(self, None, idx, unsupported)?;
                self.rflags = flags_with(self.rflags, ZF, 0);
            }
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_popcnt(
        &mut self,
        insn: &Instruction,
        space: Option<&GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        let width = dst.width();
        if !matches!(dst, Place::Register(_)) || width == 1 {
            return Err(unsupported);
        }
        let src = self.source(insn, 1, space)? & mask(width);
        let count = u64::from(src.count_ones());
        dst.write(self, None, count, unsupported)?;
        // POPCNT clears OF/SF/AF/CF/PF and sets ZF from the result.
        self.rflags = flags_with(
            self.rflags,
            OF | SF | AF | ZF | PF | CF,
            if count == 0 { ZF } else { 0 },
        );
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_crc32(
        &mut self,
        insn: &Instruction,
        space: Option<&GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        if !matches!(dst, Place::Register(_)) {
            return Err(unsupported);
        }
        let dst_width = dst.width();
        if !matches!(dst_width, 4 | 8) {
            return Err(unsupported);
        }
        let src_place = self.place(insn, 1)?;
        let src_width = src_place.width();
        if !matches!(src_width, 1 | 2 | 4 | 8) {
            return Err(unsupported);
        }
        if src_width == 8 && dst_width != 8 {
            return Err(unsupported);
        }
        let mut crc = dst.read(self, None, unsupported)? as u32;
        let src = src_place.read(self, space, unsupported)? & mask(src_width);
        for i in 0..src_width {
            crc = crc32_byte(crc, ((src >> (8 * i)) & 0xff) as u8);
        }
        // Destination is always zero-extended into the 64-bit register image.
        dst.write(self, None, u64::from(crc), unsupported)?;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_string(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Option<Result<ScalarStep, ScalarStepError>> {
        #[derive(Clone, Copy)]
        enum Kind {
            Movs,
            Stos,
            Cmps,
            Scas,
            Lods,
        }
        let (kind, width) = match insn.code() {
            Code::Movsb_m8_m8 => (Kind::Movs, 1),
            Code::Movsw_m16_m16 => (Kind::Movs, 2),
            Code::Movsd_m32_m32 => (Kind::Movs, 4),
            Code::Movsq_m64_m64 => (Kind::Movs, 8),
            Code::Stosb_m8_AL => (Kind::Stos, 1),
            Code::Stosw_m16_AX => (Kind::Stos, 2),
            Code::Stosd_m32_EAX => (Kind::Stos, 4),
            Code::Stosq_m64_RAX => (Kind::Stos, 8),
            Code::Cmpsb_m8_m8 => (Kind::Cmps, 1),
            Code::Cmpsw_m16_m16 => (Kind::Cmps, 2),
            Code::Cmpsd_m32_m32 => (Kind::Cmps, 4),
            Code::Cmpsq_m64_m64 => (Kind::Cmps, 8),
            Code::Scasb_AL_m8 => (Kind::Scas, 1),
            Code::Scasw_AX_m16 => (Kind::Scas, 2),
            Code::Scasd_EAX_m32 => (Kind::Scas, 4),
            Code::Scasq_RAX_m64 => (Kind::Scas, 8),
            Code::Lodsb_AL_m8 => (Kind::Lods, 1),
            Code::Lodsw_AX_m16 => (Kind::Lods, 2),
            Code::Lodsd_EAX_m32 => (Kind::Lods, 4),
            Code::Lodsq_RAX_m64 => (Kind::Lods, 8),
            _ => return None,
        };
        Some(self.step_string(insn, space, kind as u8, width))
    }

    fn step_string(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
        kind: u8,
        width: usize,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let space = space.ok_or(unsupported)?;
        let addr64 = matches!(insn.op0_kind(), OpKind::MemorySegRSI | OpKind::MemoryESRDI)
            || matches!(insn.op1_kind(), OpKind::MemorySegRSI | OpKind::MemoryESRDI);
        let address_mask = if addr64 { u64::MAX } else { u32::MAX as u64 };
        let repeated = insn.has_rep_prefix() || insn.has_repne_prefix();
        if repeated && self.regs[RCX] & address_mask == 0 {
            self.rip = insn.next_ip();
            return Ok(ScalarStep::Advanced);
        }
        let src_seg_base = if matches!(kind, 0 | 2 | 4) {
            match insn.memory_segment() {
                Register::FS => self.fs_base,
                Register::GS => self.gs_base,
                _ => 0,
            }
        } else {
            0
        };
        let step_bytes = width as u64;
        let delta = if self.rflags & DF != 0 {
            step_bytes.wrapping_neg()
        } else {
            step_bytes
        };
        let rsi = self.regs[RSI] & address_mask;
        let rdi = self.regs[RDI] & address_mask;
        let mut next_flags = self.rflags;
        match kind {
            0 => {
                // MOVS: [ES:RDI] <- [seg:RSI]
                let mut buf = [0u8; 8];
                space
                    .read(rsi.wrapping_add(src_seg_base), &mut buf[..width])
                    .map_err(ScalarStepError::Read)?;
                space
                    .write(rdi, &buf[..width])
                    .map_err(ScalarStepError::Write)?;
                self.regs[RSI] = rsi.wrapping_add(delta) & address_mask;
                self.regs[RDI] = rdi.wrapping_add(delta) & address_mask;
            }
            1 => {
                // STOS: [ES:RDI] <- RAX
                let bytes = self.regs[0].to_le_bytes();
                space
                    .write(rdi, &bytes[..width])
                    .map_err(ScalarStepError::Write)?;
                self.regs[RDI] = rdi.wrapping_add(delta) & address_mask;
            }
            2 => {
                // CMPS: CMP [seg:RSI], [ES:RDI]
                let mut left_buf = [0u8; 8];
                let mut right_buf = [0u8; 8];
                space
                    .read(rsi.wrapping_add(src_seg_base), &mut left_buf[..width])
                    .map_err(ScalarStepError::Read)?;
                space
                    .read(rdi, &mut right_buf[..width])
                    .map_err(ScalarStepError::Read)?;
                let left = u64::from_le_bytes(left_buf);
                let right = u64::from_le_bytes(right_buf);
                let (_, flags) = arithmetic(Mnemonic::Cmp, left, right, width, self.rflags);
                next_flags = flags;
                self.regs[RSI] = rsi.wrapping_add(delta) & address_mask;
                self.regs[RDI] = rdi.wrapping_add(delta) & address_mask;
            }
            3 => {
                // SCAS: CMP AL/AX/EAX/RAX, [ES:RDI]
                let mut right_buf = [0u8; 8];
                space
                    .read(rdi, &mut right_buf[..width])
                    .map_err(ScalarStepError::Read)?;
                let right = u64::from_le_bytes(right_buf);
                let (_, flags) = arithmetic(Mnemonic::Cmp, self.regs[0], right, width, self.rflags);
                next_flags = flags;
                self.regs[RDI] = rdi.wrapping_add(delta) & address_mask;
            }
            4 => {
                // LODS: AL/AX/EAX/RAX <- [seg:RSI]
                let mut buf = [0u8; 8];
                space
                    .read(rsi.wrapping_add(src_seg_base), &mut buf[..width])
                    .map_err(ScalarStepError::Read)?;
                let value = u64::from_le_bytes(buf);
                self.regs[0] = match width {
                    1 => (self.regs[0] & !0xff) | (value & 0xff),
                    2 => (self.regs[0] & !0xffff) | (value & 0xffff),
                    4 => value & 0xffff_ffff,
                    _ => value,
                };
                self.regs[RSI] = rsi.wrapping_add(delta) & address_mask;
            }
            _ => unreachable!(),
        }
        if repeated {
            let remaining = self.regs[RCX].wrapping_sub(1) & address_mask;
            self.regs[RCX] = remaining;
            let stop = remaining == 0
                || (matches!(kind, 2 | 3)
                    && ((insn.has_rep_prefix() && (next_flags & ZF == 0))
                        || (insn.has_repne_prefix() && (next_flags & ZF != 0))));
            if !stop {
                // A later CMPS/SCAS fault needs the instruction's input flags.
                // Only a delivered single step exposes an intermediate compare.
                if self.rflags & TF != 0 {
                    self.rflags = next_flags;
                }
                return Ok(ScalarStep::Advanced);
            }
        }
        self.rflags = next_flags;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_xchg(
        &mut self,
        insn: &Instruction,
        mut space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let left_place = self.place(insn, 0)?;
        let right_place = self.place(insn, 1)?;
        if left_place.width() != right_place.width() {
            return Err(unsupported);
        }
        let left_val = left_place.read(self, space.as_deref(), unsupported)?;
        let right_val = right_place.read(self, space.as_deref(), unsupported)?;
        // Write memory before register so a memory write fault commits no register change.
        if matches!(right_place, Place::Memory(_, _)) {
            right_place.write(self, space.as_deref_mut(), left_val, unsupported)?;
            left_place.write(self, space, right_val, unsupported)?;
        } else {
            left_place.write(self, space.as_deref_mut(), right_val, unsupported)?;
            right_place.write(self, space, left_val, unsupported)?;
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_xadd(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        let src = self.place(insn, 1)?;
        if !matches!(src, Place::Register(_)) || dst.width() != src.width() {
            return Err(unsupported);
        }
        let old_dst = dst.read(self, space.as_deref(), unsupported)?;
        let src_val = src.read(self, None, unsupported)?;
        let (sum, flags) = arithmetic(Mnemonic::Add, old_dst, src_val, dst.width(), self.rflags);
        // Write memory first so a write fault commits no register or flag change.
        // For register-register XADD, write SRC before DST so `xadd reg, reg` stores the sum.
        if matches!(dst, Place::Memory(_, _)) {
            dst.write(self, space, sum, unsupported)?;
            src.write(self, None, old_dst, unsupported)?;
        } else {
            src.write(self, None, old_dst, unsupported)?;
            dst.write(self, None, sum, unsupported)?;
        }
        self.rflags = flags;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_cmpxchg(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        let src = self.place(insn, 1)?;
        if !matches!(src, Place::Register(_)) || dst.width() != src.width() {
            return Err(unsupported);
        }
        let width = dst.width();
        let acc = Gpr {
            index: 0,
            width,
            shift: 0,
        };
        let dst_val = dst.read(self, space.as_deref(), unsupported)?;
        let src_val = src.read(self, None, unsupported)?;
        let acc_val = acc.read(&self.regs);
        let (_, flags) = arithmetic(Mnemonic::Cmp, acc_val, dst_val, width, self.rflags);
        if flags & ZF != 0 {
            dst.write(self, space, src_val, unsupported)?;
        } else {
            if matches!(dst, Place::Memory(_, _)) {
                // Architectural CMPXCHG performs a write cycle even on mismatch.
                dst.write(self, space, dst_val, unsupported)?;
            }
            acc.write(&mut self.regs, dst_val);
        }
        self.rflags = flags;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_cmpxchg_wide(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let space = space.ok_or(unsupported)?;
        let addr = self.address(insn, 0, true)?;
        match insn.code() {
            Code::Cmpxchg8b_m64 => {
                let mut buf = [0u8; 8];
                space.read(addr, &mut buf).map_err(ScalarStepError::Read)?;
                let mem_val = u64::from_le_bytes(buf);
                let expected = ((self.regs[2] & 0xffff_ffff) << 32) | (self.regs[0] & 0xffff_ffff);
                if mem_val == expected {
                    let desired =
                        ((self.regs[1] & 0xffff_ffff) << 32) | (self.regs[3] & 0xffff_ffff);
                    space
                        .write(addr, &desired.to_le_bytes())
                        .map_err(ScalarStepError::Write)?;
                    self.rflags = flags_with(self.rflags, ZF, ZF);
                } else {
                    space.write(addr, &buf).map_err(ScalarStepError::Write)?;
                    self.regs[0] = mem_val & 0xffff_ffff;
                    self.regs[2] = mem_val >> 32;
                    self.rflags = flags_with(self.rflags, ZF, 0);
                }
            }
            Code::Cmpxchg16b_m128 => {
                if addr & 15 != 0 {
                    return Err(ScalarStepError::MisalignedSimd(addr));
                }
                let mut buf = [0u8; 16];
                space.read(addr, &mut buf).map_err(ScalarStepError::Read)?;
                let mem_lo = u64::from_le_bytes(buf[..8].try_into().unwrap());
                let mem_hi = u64::from_le_bytes(buf[8..].try_into().unwrap());
                if mem_lo == self.regs[0] && mem_hi == self.regs[2] {
                    let mut desired = [0u8; 16];
                    desired[..8].copy_from_slice(&self.regs[3].to_le_bytes());
                    desired[8..].copy_from_slice(&self.regs[1].to_le_bytes());
                    space
                        .write(addr, &desired)
                        .map_err(ScalarStepError::Write)?;
                    self.rflags = flags_with(self.rflags, ZF, ZF);
                } else {
                    space.write(addr, &buf).map_err(ScalarStepError::Write)?;
                    self.regs[0] = mem_lo;
                    self.regs[2] = mem_hi;
                    self.rflags = flags_with(self.rflags, ZF, 0);
                }
            }
            _ => return Err(unsupported),
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn control(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use Mnemonic as M;
        let unsupported = ScalarStepError::Unsupported(insn.code());
        if matches!(insn.code(), Code::Retnq | Code::Retnq_imm16) {
            let sp = self.regs[RSP];
            let target = read_qword(space.ok_or(unsupported)?, sp)?;
            check_target(target)?;
            let extra = if insn.code() == Code::Retnq_imm16 {
                u64::from(insn.immediate16())
            } else {
                0
            };
            self.regs[RSP] = sp.wrapping_add(8).wrapping_add(extra);
            self.rip = target;
            return Ok(ScalarStep::Returned);
        }
        if insn.op_count() != 1 {
            return Err(unsupported);
        }
        let taken = if let Some(cond) = jcc_condition(insn.mnemonic()) {
            eval_condition(cond, self.rflags)
        } else {
            match insn.mnemonic() {
                M::Call | M::Jmp => true,
                _ => return Err(unsupported),
            }
        };
        let target = if taken {
            let target = match insn.op0_kind() {
                OpKind::NearBranch64 => insn.near_branch_target(),
                OpKind::Register | OpKind::Memory
                    if matches!(insn.code(), Code::Call_rm64 | Code::Jmp_rm64) =>
                {
                    // Resolve an IAT-like operand (including an RSP-based
                    // operand) before CALL pushes a return address.
                    self.place(insn, 0)?
                        .read(self, space.as_deref(), unsupported)?
                }
                _ => return Err(unsupported),
            };
            check_target(target)?;
            target
        } else {
            insn.next_ip()
        };
        if insn.mnemonic() == M::Call {
            let sp = self.regs[RSP].wrapping_sub(8);
            space
                .ok_or(unsupported)?
                .write(sp, &insn.next_ip().to_le_bytes())
                .map_err(ScalarStepError::Write)?;
            self.regs[RSP] = sp;
        }
        self.rip = target;
        Ok(ScalarStep::Advanced)
    }

    fn stack(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let space = space.ok_or(unsupported)?;
        match insn.code() {
            Code::Push_r64 => {
                let reg = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
                let old_sp = self.regs[RSP];
                let sp = old_sp.wrapping_sub(8);
                // Read the register before changing RSP, including PUSH RSP.
                let value = reg.read(&self.regs);
                space
                    .write(sp, &value.to_le_bytes())
                    .map_err(ScalarStepError::Write)?;
                self.regs[RSP] = sp;
            }
            Code::Pushq_imm8 | Code::Pushq_imm32 | Code::Push_rm64 => {
                let value = self.source(insn, 0, Some(space))?;
                let sp = self.regs[RSP].wrapping_sub(8);
                space
                    .write(sp, &value.to_le_bytes())
                    .map_err(ScalarStepError::Write)?;
                self.regs[RSP] = sp;
            }
            Code::Pop_r64 => {
                let reg = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
                let sp = self.regs[RSP];
                let value = read_qword(space, sp)?;
                // A POP RSP destination supersedes the ordinary increment.
                self.regs[RSP] = sp.wrapping_add(8);
                reg.write(&mut self.regs, value);
            }
            Code::Pop_rm64 => {
                let old_sp = self.regs[RSP];
                let value = read_qword(space, old_sp)?;
                // POP m64 computes its destination address using post-increment RSP.
                let new_sp = old_sp.wrapping_add(8);
                self.regs[RSP] = new_sp;
                let dst_result = self
                    .place(insn, 0)
                    .and_then(|dst| dst.write(self, Some(space), value, unsupported));
                if let Err(err) = dst_result {
                    self.regs[RSP] = old_sp;
                    return Err(err);
                }
            }
            Code::Leaveq => {
                let frame = self.regs[RBP];
                let saved = read_qword(space, frame)?;
                self.regs[RSP] = frame.wrapping_add(8);
                self.regs[RBP] = saved;
            }
            Code::Pushfq | Code::Pushfw => {
                let width = if insn.code() == Code::Pushfw { 2 } else { 8 };
                let sp = self.regs[RSP].wrapping_sub(width as u64);
                let value = (self.rflags & !RF) | 2;
                space
                    .write(sp, &value.to_le_bytes()[..width])
                    .map_err(ScalarStepError::Write)?;
                self.regs[RSP] = sp;
            }
            Code::Popfq | Code::Popfw => {
                let width = if insn.code() == Code::Popfw { 2 } else { 8 };
                let sp = self.regs[RSP];
                let mut buf = [0u8; 8];
                space
                    .read(sp, &mut buf[..width])
                    .map_err(ScalarStepError::Read)?;
                let loaded = u64::from_le_bytes(buf);
                self.rflags = apply_popf(self.rflags, loaded, width);
                self.regs[RSP] = sp.wrapping_add(width as u64);
            }
            _ => return Err(unsupported),
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_sreg_mov(
        &mut self,
        insn: &Instruction,
        mut space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        if is_segment(insn.op1_register()) {
            let value = u64::from(self.selector(insn.op1_register()).ok_or(unsupported)?);
            let dst = self.place(insn, 0)?;
            dst.write(self, space.as_deref_mut(), value, unsupported)?;
        } else if is_segment(insn.op0_register()) {
            let value = self.source(insn, 1, space.as_deref())? as u16;
            self.set_selector(insn.op0_register(), value)
                .ok_or(unsupported)?;
        } else {
            return Err(unsupported);
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn selector(&self, register: Register) -> Option<u16> {
        Some(match register {
            Register::CS => self.cs,
            Register::DS => self.ds,
            Register::ES => self.es,
            Register::FS => self.fs,
            Register::GS => self.gs,
            Register::SS => self.ss,
            _ => return None,
        })
    }

    fn set_selector(&mut self, register: Register, value: u16) -> Option<()> {
        match register {
            Register::CS => self.cs = value,
            Register::DS => self.ds = value,
            Register::ES => self.es = value,
            Register::FS => self.fs = value,
            Register::GS => self.gs = value,
            Register::SS => self.ss = value,
            _ => return None,
        }
        Some(())
    }

    fn execute_x87(
        &mut self,
        insn: &Instruction,
        value: crate::floating::ValueInstruction,
        fop: Option<u16>,
        mut space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use crate::floating::{ValueAccess, ValueFrame, ValueOutcome};
        let unsupported = ScalarStepError::Unsupported(insn.code());
        // Legacy environment images need their own pointer layout in long mode.
        if matches!(
            insn.mnemonic(),
            Mnemonic::Fldenv
                | Mnemonic::Fnstenv
                | Mnemonic::Fstenv
                | Mnemonic::Fnsave
                | Mnemonic::Fsave
                | Mnemonic::Frstor
        ) {
            return Err(unsupported);
        }
        let operands = value.x87_operands().ok_or(unsupported)?;
        if operands.waits && self.x87_status & 0x80 != 0 {
            return Err(ScalarStepError::X87Exception);
        }
        let mut frame = ValueFrame {
            eflags: self.rflags as u32,
            x87: crate::X87State {
                regs: self.x87_regs,
                control: self.x87_control,
                status: self.x87_status,
                tag: self.x87_tag,
                ..Default::default()
            },
            ..Default::default()
        };
        frame.regs[0] = self.regs[0] as u32;
        let mut address = 0;
        if let Some(access) = operands.access {
            address = self.address(insn, 0, true)?;
            let memory = space.as_deref().ok_or(unsupported)?;
            // ValueFrame's address is metadata only. All transfers use the
            // original 64-bit address and commit before the stack and flags.
            frame.address = address as u32;
            if let ValueAccess::Read(len) = access {
                memory
                    .read(address, &mut frame.operand[..usize::from(len)])
                    .map_err(ScalarStepError::Read)?;
            }
        }
        match value.evaluate(&mut frame) {
            ValueOutcome::Complete => {}
            ValueOutcome::Store { len, mask: None } if matches!(operands.access,Some(ValueAccess::Write(width)) if width==len) =>
            {
                space
                    .as_mut()
                    .ok_or(unsupported)?
                    .write(address, &frame.operand[..usize::from(len)])
                    .map_err(ScalarStepError::Write)?;
            }
            ValueOutcome::Exception(16) => return Err(ScalarStepError::X87Exception),
            _ => return Err(unsupported),
        }
        self.x87_regs = frame.x87.regs;
        self.x87_tag = frame.x87.tag;
        self.x87_control = x87_control_word(frame.x87.control);
        self.x87_status = frame.x87.status;
        if matches!(insn.mnemonic(), Mnemonic::Fninit | Mnemonic::Finit) {
            self.x87_fop = 0;
            self.x87_fip = 0;
            self.x87_fdp = 0;
        } else if let Some(fop) = fop {
            self.x87_fop = fop;
            self.x87_fip = insn.ip();
            // EXEC-CORE-8: only an unmasked exception records the data pointer.
            if operands.access.is_some() && self.x87_status & 0x80 != 0 {
                self.x87_fdp = address;
            }
        }
        if operands.flags.write_flags {
            self.rflags = (self.rflags & !0xffff_ffff) | u64::from(frame.eflags);
        }
        if operands.flags.write_gpr & 1 != 0 {
            self.regs[0] = (self.regs[0] & !0xffff) | u64::from(frame.regs[0] as u16);
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn execute_fx(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        use Mnemonic as M;
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let space = space.ok_or(unsupported)?;
        let addr = self.address(insn, 0, true)?;
        if addr & 0xf != 0 {
            return Err(ScalarStepError::GeneralProtection);
        }
        match insn.mnemonic() {
            M::Fxsave | M::Fxsave64 => {
                // Validate the complete operand, leaving the 48 software-owned
                // bytes at the end of the image untouched.
                space
                    .check(addr, 512, Access::Write)
                    .map_err(ScalarStepError::Write)?;
                let mut image = [0u8; 464];
                image[0..2].copy_from_slice(&x87_control_word(self.x87_control).to_le_bytes());
                image[2..4].copy_from_slice(&self.x87_status.to_le_bytes());
                image[6..8].copy_from_slice(&self.x87_fop.to_le_bytes());
                // REX.W selects 64-bit FIP/FDP instead of 32-bit offsets.
                let width = if insn.mnemonic() == M::Fxsave64 { 8 } else { 4 };
                image[8..8 + width].copy_from_slice(&self.x87_fip.to_le_bytes()[..width]);
                image[16..16 + width].copy_from_slice(&self.x87_fdp.to_le_bytes()[..width]);
                for logical in 0..8 {
                    let slot = ((self.x87_status >> 11) as usize + logical) & 7;
                    if self.x87_tag >> (slot * 2) & 3 != 3 {
                        image[4] |= 1 << slot;
                    }
                    image[32 + 16 * logical..42 + 16 * logical]
                        .copy_from_slice(&self.x87_regs[slot].0);
                }
                image[24..28].copy_from_slice(&self.mxcsr.to_le_bytes());
                image[28..32].copy_from_slice(&MXCSR_MASK.to_le_bytes());
                for (index, xmm) in self.xmm.iter().enumerate() {
                    let at = 160 + index * 16;
                    image[at..at + 16].copy_from_slice(xmm);
                }
                space.write(addr, &image).map_err(ScalarStepError::Write)?;
            }
            M::Fxrstor | M::Fxrstor64 => {
                let mut image = [0u8; 512];
                space
                    .read(addr, &mut image)
                    .map_err(ScalarStepError::Read)?;
                let mxcsr = u32::from_le_bytes(image[24..28].try_into().unwrap());
                let fop = u16::from_le_bytes(image[6..8].try_into().unwrap());
                if mxcsr & !MXCSR_MASK != 0 || fop & !0x7ff != 0 {
                    return Err(ScalarStepError::GeneralProtection);
                }
                let pointer = |at: usize| {
                    if insn.mnemonic() == M::Fxrstor64 {
                        u64::from_le_bytes(image[at..at + 8].try_into().unwrap())
                    } else {
                        u64::from(u32::from_le_bytes(image[at..at + 4].try_into().unwrap()))
                    }
                };
                self.x87_fop = fop;
                self.x87_fip = pointer(8);
                self.x87_fdp = pointer(16);
                self.x87_control =
                    x87_control_word(u16::from_le_bytes(image[0..2].try_into().unwrap()));
                self.x87_status = u16::from_le_bytes(image[2..4].try_into().unwrap());
                self.x87_tag = 0;
                for logical in 0..8 {
                    let slot = ((self.x87_status >> 11) as usize + logical) & 7;
                    let reg = crate::X87Register(
                        image[32 + 16 * logical..42 + 16 * logical]
                            .try_into()
                            .unwrap(),
                    );
                    self.x87_regs[slot] = reg;
                    self.x87_tag |= (if image[4] & (1 << slot) == 0 {
                        3
                    } else {
                        reg.tag()
                    }) << (2 * slot);
                }
                self.mxcsr = mxcsr;
                for (index, register) in self.xmm.iter_mut().enumerate() {
                    let at = 160 + index * 16;
                    register.copy_from_slice(&image[at..at + 16]);
                }
            }
            _ => return Err(unsupported),
        }
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }

    fn address(
        &self,
        insn: &Instruction,
        index: u32,
        dereference: bool,
    ) -> Result<u64, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        // Legacy segment bases in long mode are zero. LEA ignores all segment
        // bases, even when a segment prefix is present.
        insn.virtual_address(index, 0, |reg, _, _| {
            if reg == Register::FS && dereference {
                Some(self.fs_base)
            } else if reg == Register::GS && dereference {
                Some(self.gs_base)
            } else if reg.is_segment_register() {
                Some(0)
            } else {
                Gpr::decode(reg).map(|gpr| gpr.read(&self.regs))
            }
        })
        .ok_or(unsupported)
    }

    fn place(&self, insn: &Instruction, index: u32) -> Result<Place, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        match insn.op_kind(index) {
            OpKind::Register => Gpr::decode(insn.op_register(index))
                .map(Place::Register)
                .ok_or(unsupported),
            OpKind::Memory => {
                let width = insn.memory_size().size();
                if !matches!(width, 1 | 2 | 4 | 8) {
                    return Err(unsupported);
                }
                Ok(Place::Memory(self.address(insn, index, true)?, width))
            }
            _ => Err(unsupported),
        }
    }

    fn source(
        &self,
        insn: &Instruction,
        index: u32,
        space: Option<&GuestAddressSpace>,
    ) -> Result<u64, ScalarStepError> {
        match insn.op_kind(index) {
            OpKind::Immediate8
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => Ok(insn.immediate(index)),
            _ => self.place(insn, index)?.read(
                self,
                space,
                ScalarStepError::Unsupported(insn.code()),
            ),
        }
    }
}

const RCX: usize = 1;
const RSP: usize = 4;
const RBP: usize = 5;
const RSI: usize = 6;
const RDI: usize = 7;

fn is_lockable(insn: &Instruction) -> bool {
    use Mnemonic as M;
    match insn.mnemonic() {
        M::Xchg => insn.op0_kind() == OpKind::Memory || insn.op1_kind() == OpKind::Memory,
        M::Add
        | M::Adc
        | M::Sub
        | M::Sbb
        | M::And
        | M::Or
        | M::Xor
        | M::Inc
        | M::Dec
        | M::Neg
        | M::Not
        | M::Bts
        | M::Btr
        | M::Btc
        | M::Xadd
        | M::Cmpxchg
        | M::Cmpxchg8b
        | M::Cmpxchg16b => insn.op0_kind() == OpKind::Memory,
        _ => false,
    }
}

fn read_qword(space: &GuestAddressSpace, address: u64) -> Result<u64, ScalarStepError> {
    let mut bytes = [0; 8];
    space
        .read(address, &mut bytes)
        .map_err(ScalarStepError::Read)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Check a taken control transfer before committing it, for either execution engine.
/// The next instruction fetch still checks whether this guest address is executable.
pub fn check_target(target: u64) -> Result<(), ScalarStepError> {
    memory::canonical(target).map_err(|_| ScalarStepError::NonCanonicalTarget(target))
}

struct Decoded {
    insn: Instruction,
    operation: Operation,
}

fn fetch_decode(rip: u64, space: &GuestAddressSpace) -> Result<Decoded, ScalarStepError> {
    let fetch = space.fetch(rip);
    match (decode(rip, fetch.bytes()), fetch.stopped) {
        (Err(ScalarStepError::Incomplete), Some(error)) => Err(ScalarStepError::Fetch(error)),
        (result, _) => result,
    }
}

fn decode(rip: u64, bytes: &[u8]) -> Result<Decoded, ScalarStepError> {
    let mut decoder = Decoder::with_ip(64, bytes, rip, DecoderOptions::NONE);
    let insn = decoder.decode();
    if !insn.is_invalid() {
        Ok(Decoded {
            insn,
            operation: Operation::decode(&insn, &bytes[..insn.len()]),
        })
    } else if decoder.last_error() == DecoderError::NoMoreBytes {
        Err(ScalarStepError::Incomplete)
    } else {
        Err(ScalarStepError::InvalidEncoding)
    }
}

enum Place {
    Register(Gpr),
    Memory(u64, usize),
}

impl Place {
    fn width(&self) -> usize {
        match self {
            Self::Register(reg) => reg.width,
            Self::Memory(_, width) => *width,
        }
    }

    fn read(
        &self,
        state: &ScalarState,
        space: Option<&GuestAddressSpace>,
        unsupported: ScalarStepError,
    ) -> Result<u64, ScalarStepError> {
        match self {
            Self::Register(reg) => Ok(reg.read(&state.regs)),
            Self::Memory(address, width) => {
                let mut bytes = [0; 8];
                space
                    .ok_or(unsupported)?
                    .read(*address, &mut bytes[..*width])
                    .map_err(ScalarStepError::Read)?;
                Ok(u64::from_le_bytes(bytes))
            }
        }
    }

    fn write(
        &self,
        state: &mut ScalarState,
        space: Option<&mut GuestAddressSpace>,
        value: u64,
        unsupported: ScalarStepError,
    ) -> Result<(), ScalarStepError> {
        match self {
            Self::Register(reg) => reg.write(&mut state.regs, value),
            Self::Memory(address, width) => space
                .ok_or(unsupported)?
                .write(*address, &value.to_le_bytes()[..*width])
                .map_err(ScalarStepError::Write)?,
        }
        Ok(())
    }
}

const CF: u64 = 1;
const PF: u64 = 1 << 2;
const AF: u64 = 1 << 4;
const ZF: u64 = 1 << 6;
const SF: u64 = 1 << 7;
const TF: u64 = 1 << 8;
const DF: u64 = 1 << 10;
const OF: u64 = 1 << 11;
const RF: u64 = 1 << 16;

#[derive(Clone, Copy)]
enum Condition {
    O,
    No,
    B,
    Ae,
    E,
    Ne,
    Be,
    A,
    S,
    Ns,
    P,
    Np,
    L,
    Ge,
    Le,
    G,
}

fn eval_condition(cond: Condition, flags: u64) -> bool {
    match cond {
        Condition::O => flags & OF != 0,
        Condition::No => flags & OF == 0,
        Condition::B => flags & CF != 0,
        Condition::Ae => flags & CF == 0,
        Condition::E => flags & ZF != 0,
        Condition::Ne => flags & ZF == 0,
        Condition::Be => flags & (CF | ZF) != 0,
        Condition::A => flags & (CF | ZF) == 0,
        Condition::S => flags & SF != 0,
        Condition::Ns => flags & SF == 0,
        Condition::P => flags & PF != 0,
        Condition::Np => flags & PF == 0,
        Condition::L => signed_less(flags),
        Condition::Ge => !signed_less(flags),
        Condition::Le => flags & ZF != 0 || signed_less(flags),
        Condition::G => flags & ZF == 0 && !signed_less(flags),
    }
}

fn jcc_condition(mnemonic: Mnemonic) -> Option<Condition> {
    use Mnemonic as M;
    Some(match mnemonic {
        M::Jo => Condition::O,
        M::Jno => Condition::No,
        M::Jb => Condition::B,
        M::Jae => Condition::Ae,
        M::Je => Condition::E,
        M::Jne => Condition::Ne,
        M::Jbe => Condition::Be,
        M::Ja => Condition::A,
        M::Js => Condition::S,
        M::Jns => Condition::Ns,
        M::Jp => Condition::P,
        M::Jnp => Condition::Np,
        M::Jl => Condition::L,
        M::Jge => Condition::Ge,
        M::Jle => Condition::Le,
        M::Jg => Condition::G,
        _ => return None,
    })
}

fn setcc_condition(mnemonic: Mnemonic) -> Option<Condition> {
    use Mnemonic as M;
    Some(match mnemonic {
        M::Seto => Condition::O,
        M::Setno => Condition::No,
        M::Setb => Condition::B,
        M::Setae => Condition::Ae,
        M::Sete => Condition::E,
        M::Setne => Condition::Ne,
        M::Setbe => Condition::Be,
        M::Seta => Condition::A,
        M::Sets => Condition::S,
        M::Setns => Condition::Ns,
        M::Setp => Condition::P,
        M::Setnp => Condition::Np,
        M::Setl => Condition::L,
        M::Setge => Condition::Ge,
        M::Setle => Condition::Le,
        M::Setg => Condition::G,
        _ => return None,
    })
}

fn cmov_condition(mnemonic: Mnemonic) -> Option<Condition> {
    use Mnemonic as M;
    Some(match mnemonic {
        M::Cmovo => Condition::O,
        M::Cmovno => Condition::No,
        M::Cmovb => Condition::B,
        M::Cmovae => Condition::Ae,
        M::Cmove => Condition::E,
        M::Cmovne => Condition::Ne,
        M::Cmovbe => Condition::Be,
        M::Cmova => Condition::A,
        M::Cmovs => Condition::S,
        M::Cmovns => Condition::Ns,
        M::Cmovp => Condition::P,
        M::Cmovnp => Condition::Np,
        M::Cmovl => Condition::L,
        M::Cmovge => Condition::Ge,
        M::Cmovle => Condition::Le,
        M::Cmovg => Condition::G,
        _ => return None,
    })
}

fn mask(width: usize) -> u64 {
    u64::MAX >> (64 - 8 * width)
}

fn sign_extend_bits(value: u64, width: usize) -> u64 {
    let shift = 64 - 8 * width;
    (((value << shift) as i64) >> shift) as u64
}

fn is_segment(register: Register) -> bool {
    matches!(
        register,
        Register::CS | Register::DS | Register::ES | Register::FS | Register::GS | Register::SS
    )
}

fn flags_with(previous: u64, defined: u64, result: u64) -> u64 {
    (previous & !defined) | result
}

fn flag(condition: bool, bit: u64) -> u64 {
    if condition { bit } else { 0 }
}

/// One byte of the SSE4.2 CRC32 residual (Castagnoli polynomial, reflected).
fn crc32_byte(crc: u32, byte: u8) -> u32 {
    let mut value = crc ^ u32::from(byte);
    for _ in 0..8 {
        value = if value & 1 != 0 {
            (value >> 1) ^ 0x82f6_3b78
        } else {
            value >> 1
        };
    }
    value
}

fn signed_less(flags: u64) -> bool {
    (flags & SF != 0) != (flags & OF != 0)
}

fn arithmetic(op: Mnemonic, left: u64, right: u64, width: usize, flags: u64) -> (u64, u64) {
    let mask = mask(width);
    let sign = 1 << (8 * width - 1);
    let left = left & mask;
    let right = right & mask;
    let (value, defined, extra) = match op {
        Mnemonic::Add | Mnemonic::Adc => {
            let cf_in = u64::from(op == Mnemonic::Adc && flags & CF != 0);
            let wide = u128::from(left) + u128::from(right) + u128::from(cf_in);
            let value = (wide as u64) & mask;
            (
                value,
                CF | AF | OF,
                flag(wide > u128::from(mask), CF)
                    | flag((left ^ right ^ value) & 0x10 != 0, AF)
                    | flag(!(left ^ right) & (left ^ value) & sign != 0, OF),
            )
        }
        Mnemonic::Sub | Mnemonic::Sbb | Mnemonic::Cmp => {
            let cf_in = u64::from(op == Mnemonic::Sbb && flags & CF != 0);
            let rhs = u128::from(right) + u128::from(cf_in);
            let value = left.wrapping_sub(right).wrapping_sub(cf_in) & mask;
            (
                value,
                CF | AF | OF,
                flag(u128::from(left) < rhs, CF)
                    | flag((left ^ right ^ value) & 0x10 != 0, AF)
                    | flag((left ^ right) & (left ^ value) & sign != 0, OF),
            )
        }
        // AF is undefined for logical operations; preserve it.
        Mnemonic::And => (left & right, CF | OF, 0),
        Mnemonic::Or => (left | right, CF | OF, 0),
        Mnemonic::Xor => (left ^ right, CF | OF, 0),
        _ => unreachable!("classified integer operation"),
    };
    let result = extra
        | flag((value as u8).count_ones() & 1 == 0, PF)
        | flag(value == 0, ZF)
        | flag(value & sign != 0, SF);
    (value, flags_with(flags, defined | PF | ZF | SF, result))
}

/// Apply a user-mode `POPF`/`POPFQ`/`POPFW` image to the current flags.
///
/// `IF` stays unchanged at CPL 3 with IOPL 0. `POPFQ` may write `AC` and `ID`.
/// `POPFW` uses only the low 16 bits of that mask.
pub fn apply_popf(previous: u64, loaded: u64, width: usize) -> u64 {
    const USER: u64 =
        CF | PF | AF | ZF | SF | DF | OF | (1 << 8) | (1 << 14) | (1 << 18) | (1 << 21);
    let mask = if width == 2 { USER & 0xffff } else { USER };
    ((previous & !mask) | (loaded & mask)) | 2
}

impl ScalarState {
    fn execute_double_shift(
        &mut self,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<ScalarStep, ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        let dst = self.place(insn, 0)?;
        if dst.width() == 1 {
            return Err(unsupported);
        }
        let source = self.source(insn, 1, space.as_deref())?;
        let count = self.source(insn, 2, space.as_deref())?;
        let left = dst.read(self, space.as_deref(), unsupported)?;
        let (value, flags) = double_shift(
            insn.mnemonic() == Mnemonic::Shld,
            left,
            source,
            count,
            dst.width(),
            self.rflags,
        );
        dst.write(self, space, value, unsupported)?;
        self.rflags = flags;
        self.rip = insn.next_ip();
        Ok(ScalarStep::Advanced)
    }
}

fn double_shift(
    left_shift: bool,
    value: u64,
    source: u64,
    count: u64,
    width: usize,
    flags: u64,
) -> (u64, u64) {
    let bits = (8 * width) as u32;
    let mask = mask(width);
    let value = value & mask;
    let source = source & mask;
    let count = (count & if width == 8 { 63 } else { 31 }) as u32;
    if count == 0 {
        return (value, flags);
    }
    let concat = if left_shift {
        (u128::from(value) << bits) | u128::from(source)
    } else {
        (u128::from(source) << bits) | u128::from(value)
    };
    let result = if width == 2 && count > 16 {
        if left_shift {
            u64::from(((concat as u32).rotate_left(count) >> 16) as u16)
        } else {
            u64::from((concat as u32).rotate_right(count) as u16)
        }
    } else if left_shift {
        ((concat << count) >> bits) as u64
    } else {
        (concat >> count) as u64
    } & mask;
    let carry_bit = if left_shift {
        bits * 2 - count
    } else {
        count - 1
    };
    let carry = u64::from(concat & (1u128 << carry_bit) != 0);
    let mut defined = CF | PF | ZF | SF;
    let mut extra = carry
        | flag((result as u8).count_ones() & 1 == 0, PF)
        | flag(result == 0, ZF)
        | flag(result & (1 << (bits - 1)) != 0, SF);
    if count == 1 {
        defined |= OF;
        extra |= u64::from(((value ^ result) >> (bits - 1)) & 1 != 0) * OF;
    }
    (result, flags_with(flags, defined, extra))
}

fn signed_multiply(left: u64, right: u64, width: usize, flags: u64) -> (u64, u64) {
    let shift = 64 - 8 * width;
    let sign_extend = |low: u64| i128::from(((low << shift) as i64) >> shift);
    let product = sign_extend(left) * sign_extend(right);
    let low = product as u64;
    let overflow = product != sign_extend(low);
    (low, flags_with(flags, CF | OF, flag(overflow, CF | OF)))
}

fn shift_rotate(op: Mnemonic, left: u64, count: u64, width: usize, flags: u64) -> (u64, u64) {
    let bits = (8 * width) as u32;
    let mask = mask(width);
    let left = left & mask;
    let count = (count & if width == 8 { 63 } else { 31 }) as u32;
    if count == 0 {
        return (left, flags);
    }
    match op {
        Mnemonic::Rol => {
            let r = count % bits;
            let value = if r == 0 {
                left
            } else {
                ((left << r) | (left >> (bits - r))) & mask
            };
            let carry = value & 1;
            let next_flags = if count == 1 {
                flags_with(
                    flags,
                    CF | OF,
                    carry | (((value >> (bits - 1)) ^ carry) * OF),
                )
            } else {
                flags_with(flags, CF, carry)
            };
            (value, next_flags)
        }
        Mnemonic::Ror => {
            let r = count % bits;
            let value = if r == 0 {
                left
            } else {
                ((left >> r) | (left << (bits - r))) & mask
            };
            let msb = (value >> (bits - 1)) & 1;
            let next_flags = if count == 1 {
                let second = (value >> (bits - 2)) & 1;
                flags_with(flags, CF | OF, msb | ((msb ^ second) * OF))
            } else {
                flags_with(flags, CF, msb)
            };
            (value, next_flags)
        }
        Mnemonic::Shl => {
            let (value, carry) = if count < bits {
                ((left << count) & mask, (left >> (bits - count)) & 1)
            } else if count == bits {
                (0, left & 1)
            } else {
                (0, 0)
            };
            let sign_bit = (value >> (bits - 1)) & 1;
            let mut defined = CF | PF | ZF | SF;
            let mut extra = carry;
            if count == 1 {
                defined |= OF;
                extra |= (sign_bit ^ carry) * OF;
            }
            let result = extra
                | flag((value as u8).count_ones() & 1 == 0, PF)
                | flag(value == 0, ZF)
                | flag(sign_bit != 0, SF);
            (value, flags_with(flags, defined, result))
        }
        Mnemonic::Shr => {
            let (value, carry) = if count < bits {
                (left >> count, (left >> (count - 1)) & 1)
            } else if count == bits {
                (0, (left >> (bits - 1)) & 1)
            } else {
                (0, 0)
            };
            let sign_bit = (value >> (bits - 1)) & 1;
            let mut defined = CF | PF | ZF | SF;
            let mut extra = carry;
            if count == 1 {
                defined |= OF;
                extra |= ((left >> (bits - 1)) & 1) * OF;
            }
            let result = extra
                | flag((value as u8).count_ones() & 1 == 0, PF)
                | flag(value == 0, ZF)
                | flag(sign_bit != 0, SF);
            (value, flags_with(flags, defined, result))
        }
        Mnemonic::Rcl | Mnemonic::Rcr => {
            let n = count % (bits + 1);
            if n == 0 {
                return (left, flags);
            }
            let cf = u128::from(flags & CF != 0);
            let extended = (cf << bits) | u128::from(left);
            let width_bits = bits + 1;
            let all = if width_bits == 65 {
                u128::MAX >> 63
            } else {
                (1u128 << width_bits) - 1
            };
            let rotated = if op == Mnemonic::Rcl {
                ((extended << n) | (extended >> (width_bits - n))) & all
            } else {
                ((extended >> n) | (extended << (width_bits - n))) & all
            };
            let value = (rotated as u64) & mask;
            let carry = u64::from(rotated & (1u128 << bits) != 0);
            let mut defined = CF;
            let mut extra = carry;
            if count == 1 {
                defined |= OF;
                let of = if op == Mnemonic::Rcl {
                    u64::from((value >> (bits - 1)) & 1 != carry)
                } else {
                    ((value >> (bits - 1)) ^ (value >> (bits - 2))) & 1
                };
                extra |= of * OF;
            }
            (value, flags_with(flags, defined, extra))
        }
        Mnemonic::Sar => {
            let signed = sign_extend_bits(left, width) as i64;
            let (value, carry) = if count < bits {
                (
                    ((signed >> count) as u64) & mask,
                    ((signed >> (count - 1)) & 1) as u64,
                )
            } else if signed < 0 {
                (mask, 1)
            } else {
                (0, 0)
            };
            let sign_bit = (value >> (bits - 1)) & 1;
            let mut defined = CF | PF | ZF | SF;
            if count == 1 {
                defined |= OF;
            }
            let result = carry
                | flag((value as u8).count_ones() & 1 == 0, PF)
                | flag(value == 0, ZF)
                | flag(sign_bit != 0, SF);
            (value, flags_with(flags, defined, result))
        }
        _ => unreachable!("classified shift or rotate operation"),
    }
}

struct Gpr {
    index: usize,
    width: usize,
    shift: usize,
}

impl Gpr {
    fn decode(reg: Register) -> Option<Self> {
        if !reg.is_gpr() {
            return None;
        }
        // Resolve AH–BH before indexing: those names select bits 8–15 of
        // RAX–RBX, not low bytes of registers 4–7.
        Some(Self {
            index: reg.full_register().number(),
            width: reg.size(),
            shift: if matches!(
                reg,
                Register::AH | Register::CH | Register::DH | Register::BH
            ) {
                8
            } else {
                0
            },
        })
    }

    fn read(&self, regs: &[u64; 16]) -> u64 {
        (regs[self.index] >> self.shift) & mask(self.width)
    }

    fn write(&self, regs: &mut [u64; 16], value: u64) {
        let mask = mask(self.width);
        let slot = &mut regs[self.index];
        if self.width >= 4 {
            *slot = value & mask;
        } else {
            *slot = (*slot & !(mask << self.shift)) | ((value & mask) << self.shift);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_moves_use_full_registers_and_correct_aliases() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.rflags = 0x8d7;
        // mov r8, 0x8877665544332211
        s.step_scalar(&[0x49, 0xb8, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
            .unwrap();
        assert_eq!(s.regs[8], 0x8877_6655_4433_2211);
        s.regs[9] = 0xfedc_ba98_7654_3210;
        s.step_scalar(&[0x66, 0x45, 0x89, 0xc1]).unwrap(); // mov r9w, r8w
        assert_eq!(s.regs[9], 0xfedc_ba98_7654_2211);
        s.step_scalar(&[0x45, 0x89, 0xc1]).unwrap(); // mov r9d, r8d
        assert_eq!(s.regs[9], 0x4433_2211);
        s.step_scalar(&[0x49, 0xc7, 0xc1, 0xf0, 0xff, 0xff, 0xff])
            .unwrap(); // mov r9, -16 (sign-extended imm32)
        assert_eq!(s.regs[9], u64::MAX - 15);

        s.regs[0] = 0x0102_0304_0506_ab12;
        s.regs[4] = 0x34;
        s.step_scalar(&[0x88, 0xe0]).unwrap(); // mov al, ah
        assert_eq!(s.regs[0], 0x0102_0304_0506_abab);
        s.step_scalar(&[0x40, 0x88, 0xe0]).unwrap(); // mov al, spl
        assert_eq!(s.regs[0], 0x0102_0304_0506_ab34);
        s.step_scalar(&[0x88, 0xc4]).unwrap(); // mov ah, al
        assert_eq!(s.regs[0], 0x0102_0304_0506_3434);
        s.step_scalar(&[0x45, 0x88, 0xc7]).unwrap(); // mov r15b, r8b
        assert_eq!(s.regs[15], 0x11);
        assert_eq!(s.rip, 0x1_1234_0022);
        assert_eq!(s.rflags, 0x8d7);
    }

    #[test]
    fn register_movsxd_sign_extends_only_the_low_dword() {
        let base = 0x1_1234_0000;
        let mut s = ScalarState::new(base);
        s.rflags = 0xed7;
        s.regs[8] = 0x1234_5678_8000_0000;
        s.regs[9] = u64::MAX;
        s.step_scalar(&[0x4d, 0x63, 0xc8]).unwrap(); // movsxd r9, r8d
        assert_eq!(s.regs[8], 0x1234_5678_8000_0000);
        assert_eq!(s.regs[9], 0xffff_ffff_8000_0000);
        s.regs[8] = 0xfedc_ba98_7fff_ffff;
        s.step_scalar(&[0x4d, 0x63, 0xc0]).unwrap(); // movsxd r8, r8d
        assert_eq!((s.regs[8], s.rflags, s.rip), (0x7fff_ffff, 0xed7, base + 6));
    }

    #[test]
    fn memory_movsxd_reads_a_dword_and_preserves_flags() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut memory = GuestAddressSpace::new(2);
        memory.map_zeroed(code, page, rw).unwrap();
        memory.map_zeroed(data, page, rw).unwrap();
        memory.write(code, &[0x4d, 0x63, 0x08]).unwrap(); // movsxd r9, dword [r8]
        memory.write(data + page - 4, &[1, 0, 0, 0x80]).unwrap();
        memory
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        s.rflags = 0xed7;
        s.regs[8] = data + page - 4;
        let mut expected = s.clone();
        expected.regs[9] = 0xffff_ffff_8000_0001;
        expected.rip = code + 3;
        assert_eq!(s.step(&mut memory), Ok(ScalarStep::Advanced));
        assert_eq!(s, expected);
    }

    #[test]
    fn memory_movnti_stores_like_mov_at_both_widths() {
        let base = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut memory = GuestAddressSpace::new(2);
        memory.map_zeroed(base, page, rw).unwrap();
        memory.map_zeroed(data, page, rw).unwrap();
        // movnti [r8], rcx ; movnti dword [r8+8], ecx
        memory
            .write(
                base,
                &[0x49, 0x0f, 0xc3, 0x08, 0x41, 0x0f, 0xc3, 0x48, 0x08],
            )
            .unwrap();
        memory
            .protect(
                base,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(base);
        s.rflags = 0xed7;
        s.regs[1] = 0x1122_3344_5566_7788;
        s.regs[8] = data;
        assert_eq!(s.step(&mut memory), Ok(ScalarStep::Advanced));
        assert_eq!(s.step(&mut memory), Ok(ScalarStep::Advanced));
        let mut stored = [0u8; 16];
        memory.read(data, &mut stored).unwrap();
        assert_eq!(&stored[..8], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&stored[8..12], &0x5566_7788u32.to_le_bytes());
        assert_eq!(&stored[12..], &[0, 0, 0, 0]);
        assert_eq!(s.regs[1], 0x1122_3344_5566_7788);
        assert_eq!((s.rflags, s.rip), (0xed7, base + 9));
    }

    #[test]
    fn lea_uses_full_rip_and_64_or_32_bit_address_arithmetic() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.step_scalar(&[0x4c, 0x8d, 0x15, 0xfa, 0xff, 0xff, 0xff])
            .unwrap(); // lea r10, [rip - 6]
        assert_eq!(s.regs[10], 0x1_1234_0001);
        assert_eq!(s.rip, 0x1_1234_0007);
        s.step_scalar(&[0x67, 0x4c, 0x8d, 0x15, 0xfa, 0xff, 0xff, 0xff])
            .unwrap(); // lea r10, [eip - 6]
        assert_eq!(s.regs[10], 0x1234_0009);

        s.regs[8] = 0x1_ffff_fff0;
        s.regs[9] = 0x34;
        s.step_scalar(&[0x4f, 0x8d, 0x64, 0x08, 0xf0]).unwrap(); // lea r12, [r8 + r9 - 16]
        assert_eq!(s.regs[12], 0x2_0000_0014);
        s.step_scalar(&[0x67, 0x4f, 0x8d, 0x64, 0x08, 0xf0])
            .unwrap();
        assert_eq!(s.regs[12], 0x14);
    }

    #[test]
    fn executable_fetch_does_not_require_bytes_past_a_complete_instruction() {
        let base = 0x1_1234_0000;
        let page = PAGE_SIZE as u64;
        let mut memory = GuestAddressSpace::new(1);
        memory
            .map_zeroed(
                base,
                page,
                Permissions {
                    write: true,
                    ..Permissions::default()
                },
            )
            .unwrap();
        let pc = base + page - 3;
        memory.write(pc, &[0xb0, 7, 0x48]).unwrap(); // mov al, 7; incomplete REX
        let mut state = ScalarState::new(pc);
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::Fetch(MemoryError::PermissionDenied {
                address: pc,
                access: Access::Execute,
            }))
        );
        assert_eq!(state, ScalarState::new(pc));
        memory
            .protect(
                base,
                page,
                Permissions {
                    execute: true,
                    ..Permissions::default()
                },
            )
            .unwrap();
        state.step(&mut memory).unwrap();
        assert_eq!(state.regs[0], 7);
        assert_eq!(state.rip, base + page - 1);
        let before = state.clone();
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::Fetch(MemoryError::Unmapped(base + page)))
        );
        assert_eq!(state, before);
    }

    #[test]
    fn memory_operands_use_guest_permissions_and_do_not_partially_commit() {
        let base = 0x2_0000_0000;
        let page = PAGE_SIZE as u64;
        let mut memory = GuestAddressSpace::new(3);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        memory.map_zeroed(base, 3 * page, rw).unwrap();
        memory
            .write(
                base,
                &[
                    0x48, 0x89, 0x44, 0x24, 8, // mov [rsp+8], rax
                    0x4c, 0x8b, 0x5c, 0x24, 8, // mov r11, [rsp+8]
                    0x48, 0x83, 0x04, 0x24, 1, // add qword ptr [rsp], 1
                    0x64, 0x48, 0x8b, 0x04, 0x24, // mov rax, fs:[rsp]
                    0xf0, 0x48, 0x8b, 0x04, 0x24, // lock mov rax, [rsp] (invalid LOCK)
                ],
            )
            .unwrap();
        memory
            .protect(
                base,
                page,
                Permissions {
                    execute: true,
                    read: true,
                    write: false,
                },
            )
            .unwrap();
        let mut state = ScalarState::new(base);
        state.regs[0] = 0x1_abcd_4321;
        state.regs[4] = base + page;
        state.step(&mut memory).unwrap();
        state.step(&mut memory).unwrap();
        assert_eq!(state.regs[11], 0x1_abcd_4321);

        let edge = base + 2 * page - 4;
        state.regs[4] = edge;
        memory.write(edge, &u64::MAX.to_le_bytes()).unwrap();
        memory
            .protect(base + 2 * page, page, Permissions { write: false, ..rw })
            .unwrap();
        let before = state.clone();
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::Write(MemoryError::PermissionDenied {
                address: base + 2 * page,
                access: Access::Write,
            }))
        );
        assert_eq!(state, before);
        let mut observed = [0; 8];
        memory.read(edge, &mut observed).unwrap();
        assert_eq!(observed, u64::MAX.to_le_bytes());

        memory.protect(base + 2 * page, page, rw).unwrap();
        state.step(&mut memory).unwrap();
        memory.read(edge, &mut observed).unwrap();
        assert_eq!(observed, [0; 8]);
        state.step(&mut memory).unwrap();
        assert_eq!(state.regs[0], 0);
        let before = state.clone();
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::InvalidEncoding)
        );
        assert_eq!(state, before);
        memory.read(edge, &mut observed).unwrap();
        assert_eq!(observed, [0; 8]);
    }

    #[test]
    fn arithmetic_produces_width_specific_flags_and_preserves_undefined_bits() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.regs[0] = u64::MAX;
        s.rflags = 0x202;
        s.step_scalar(&[0x48, 0x83, 0xc0, 1]).unwrap(); // add rax, 1
        assert_eq!((s.regs[0], s.rflags), (0, 0x257));
        s.regs[0] = i64::MAX as u64;
        s.step_scalar(&[0x48, 0x83, 0xc0, 1]).unwrap();
        assert_eq!((s.regs[0], s.rflags), (1 << 63, 0xa96));
        s.regs[0] = 0;
        s.step_scalar(&[0x48, 0x83, 0xf8, 1]).unwrap(); // cmp rax, 1
        assert_eq!((s.regs[0], s.rflags), (0, 0x297));
        s.step_scalar(&[0x48, 0x83, 0xe8, 1]).unwrap(); // sub rax, 1
        assert_eq!((s.regs[0], s.rflags), (u64::MAX, 0x297));
        s.step_scalar(&[0x83, 0xe0, 0]).unwrap(); // and eax, 0
        assert_eq!((s.regs[0], s.rflags), (0, 0x256));
        s.regs[0] = u64::MAX;
        s.step_scalar(&[0x48, 0x31, 0xc0]).unwrap(); // xor rax, rax
        assert_eq!((s.regs[0], s.rflags), (0, 0x256));
        s.regs[0] = 1 << 63;
        s.step_scalar(&[0x48, 0xc1, 0xc0, 1]).unwrap(); // rol rax, 1
        assert_eq!((s.regs[0], s.rflags), (1, 0xa57));
        s.step_scalar(&[0x48, 0xc1, 0xc0, 64]).unwrap(); // masked count zero
        assert_eq!((s.regs[0], s.rflags), (1, 0xa57));
    }

    #[test]
    fn register_imul_truncates_and_sets_only_signed_overflow_flags() {
        let upper = 0x8765_4321_9876_0000;
        let cases: &[(&[u8], u64, u64, u64, bool)] = &[
            // imul r8w/r8d/r8, r9w/r9d/r9
            (
                &[0x66, 0x45, 0x0f, 0xaf, 0xc1],
                upper | 0xfffd,
                7,
                upper | 0xffeb,
                false,
            ),
            (
                &[0x66, 0x45, 0x0f, 0xaf, 0xc1],
                upper | 0x8000,
                u64::MAX,
                upper | 0x8000,
                true,
            ),
            (&[0x45, 0x0f, 0xaf, 0xc1], upper | 2, 3, 0xc962_0006, true),
            (
                &[0x45, 0x0f, 0xaf, 0xc1],
                u64::MAX - 2,
                7,
                0xffff_ffeb,
                false,
            ),
            (&[0x4d, 0x0f, 0xaf, 0xc1], 1 << 63, 1, 1 << 63, false),
            (&[0x4d, 0x0f, 0xaf, 0xc1], 1 << 63, u64::MAX, 1 << 63, true),
            // imul r8, r8, reading the original destination twice.
            (&[0x4d, 0x0f, 0xaf, 0xc0], u64::MAX - 5, 0, 36, false),
        ];
        for &(bytes, left, right, expected, overflow) in cases {
            let base = 0x1_1234_0000;
            let mut s = ScalarState::new(base);
            s.regs[8] = left;
            s.regs[9] = right;
            s.rflags = if overflow { 0x6d6 } else { 0xed7 };
            s.step_scalar(bytes).unwrap();
            assert_eq!(
                (s.regs[8], s.regs[9], s.rip),
                (expected, right, base + bytes.len() as u64)
            );
            assert_eq!(s.rflags, if overflow { 0xed7 } else { 0x6d6 });
        }
    }

    #[test]
    fn signed_and_unsigned_set_write_the_byte_without_changing_flags() {
        let base = 0x1_1234_0000;
        let initial = 0x1234_5678_9abc_def0;
        for (sign_overflow, signed) in [(0, 0), (SF, 1), (OF, 1), (SF | OF, 0)] {
            for (carry, unsigned) in [(0, 0), (CF, 1)] {
                let mut s = ScalarState::new(base);
                s.rflags |= sign_overflow | carry | ZF | PF;
                s.regs[0] = initial;
                s.regs[9] = initial;
                let saved = s.rflags;
                s.step_scalar(&[0x0f, 0x9c, 0xc4]).unwrap(); // setl ah
                assert_eq!(
                    (s.regs[0], s.rflags, s.rip),
                    ((initial & !0xff00) | (signed << 8), saved, base + 3)
                );
                s.step_scalar(&[0x41, 0x0f, 0x92, 0xc1]).unwrap(); // setb r9b
                assert_eq!(
                    (s.regs[9], s.rflags, s.rip),
                    ((initial & !0xff) | unsigned, saved, base + 7)
                );
            }
        }
    }

    #[test]
    fn register_test_sets_width_specific_flags_without_writing_operands() {
        let cases: &[(&[u8], u64, u64, u64)] = &[
            // test r8b/r8w/r8d/r8, r9b/r9w/r9d/r9
            (&[0x45, 0x84, 0xc8], 0x1_0081, 0x2_0080, SF),
            (&[0x66, 0x45, 0x85, 0xc8], 0x10000, 0x10001, ZF | PF),
            (&[0x45, 0x85, 0xc8], 0x1_8000_0003, 0xffff_ffff, SF | PF),
            (&[0x4d, 0x85, 0xc8], 1 << 63, u64::MAX, SF | PF),
        ];
        for &(bytes, left, right, expected) in cases {
            let base = 0x1_1234_0000;
            let mut s = ScalarState::new(base);
            s.regs[8] = left;
            s.regs[9] = right;
            s.rflags = OF | CF | ZF | PF | SF | AF | 0x202;
            let regs = s.regs;
            s.step_scalar(bytes).unwrap();
            assert_eq!(
                (s.regs, s.rflags, s.rip),
                (regs, expected | AF | 0x202, base + bytes.len() as u64)
            );
        }
    }

    #[test]
    fn multibyte_alignment_nops_only_advance_rip() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.regs[0] = 0x0000_8000_0000_0000;
        s.rflags = 0xed7;
        s.xmm[0] = [0x5a; 16];
        let mut expected = s.clone();
        for bytes in [
            &[0x0f, 0x1f, 0x40, 0][..],                           // nopl 0(rax)
            &[0x66, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0], // nopw with SIB and disp32
            &[0xf3, 0x0f, 0x1e, 0xfa],                            // endbr64
            &[0xf3, 0x0f, 0x1e, 0xfb],                            // endbr32
        ] {
            expected.rip += bytes.len() as u64;
            assert_eq!(s.step_scalar(bytes), Ok(ScalarStep::Advanced));
            assert_eq!(s, expected);
        }
    }

    #[test]
    fn register_cmov_selects_and_clears_the_high_dword_even_when_not_taken() {
        let base = 0x1_1234_0000;
        let old = 0x8765_4321_dead_beef;
        let source = 0x1234_5678_8000_0001;
        for (flags, le, ns) in [
            (0, false, true),
            (ZF, true, true),
            (SF, true, false),
            (OF, true, true),
            (SF | OF, false, false),
        ] {
            for (opcode, take) in [(0x4e, le), (0x49, ns)] {
                let mut s = ScalarState::new(base);
                s.regs[8] = old;
                s.regs[9] = source;
                s.rflags |= flags | CF | PF;
                let mut expected = s.clone();
                expected.regs[8] = (if take { source } else { old }) & 0xffff_ffff;
                expected.rip += 4;
                s.step_scalar(&[0x45, 0x0f, opcode, 0xc1]).unwrap(); // cmovle/ns r8d, r9d
                assert_eq!(s, expected);
            }
        }
    }

    #[test]
    fn unsupported_forms_remain_rejected_without_committing() {
        let base = 0x1_1234_0000;
        let page = PAGE_SIZE as u64;
        let mut memory = GuestAddressSpace::new(1);
        memory
            .map_zeroed(
                base,
                page,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        let mut state = ScalarState::new(base);
        state.regs[0] = base;
        let before = state.clone();
        for bytes in [
            &[0x63, 0xc0][..], // movsxd eax, eax
            &[0x0f, 0x05],     // syscall
            &[0xf4],           // hlt
        ] {
            memory.write(base, bytes).unwrap();
            assert!(matches!(
                state.step(&mut memory),
                Err(ScalarStepError::Unsupported(_))
            ));
            assert_eq!(state, before);
        }
    }

    #[test]
    fn flag_stack_double_shift_rotate_and_lods_follow_architectural_rules() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.regs[0] = 0x0000_0000_0000_00aa;
        s.rflags = CF | PF | AF | ZF | SF | 0x202;
        s.step_scalar(&[0x9f]).unwrap(); // lahf
        assert_eq!(
            (s.regs[0] >> 8) as u8,
            (CF | PF | AF | ZF | SF | 0x02) as u8
        );
        s.regs[0] = 0x0000_0000_0000_c500;
        s.step_scalar(&[0x9e]).unwrap(); // sahf
        assert_eq!(s.rflags & (CF | PF | AF | ZF | SF), CF | PF | ZF | SF);
        assert_eq!(s.rflags & AF, 0);

        s.regs[0] = 0x8000_0000_0000_0001;
        s.rflags = CF | 0x202;
        s.step_scalar(&[0x48, 0xd1, 0xd0]).unwrap(); // rcl rax, 1
        assert_eq!(s.regs[0], 0x0000_0000_0000_0003);
        assert_eq!(s.rflags & CF, CF);

        s.regs[0] = 0x1234;
        s.regs[1] = 0xf000_0000_0000_0000;
        s.rflags = 0x202;
        s.step_scalar(&[0x48, 0x0f, 0xa4, 0xc8, 0x04]).unwrap(); // shld rax, rcx, 4
        assert_eq!(s.regs[0], 0x1234f);
        s.regs[0] = 0x1234;
        s.regs[1] = 0xb;
        s.step_scalar(&[0x48, 0x0f, 0xac, 0xc8, 0x04]).unwrap(); // shrd rax, rcx, 4
        assert_eq!(s.regs[0], 0xb000_0000_0000_0123);

        let code = 0x1_1234_0000;
        let stack = 0x2_3456_0000;
        let data = 0x3_4567_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(3);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(stack, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(data, &[0x5a, 0x00]).unwrap();
        mem.write(
            code,
            &[
                0x9c, // pushfq
                0x9d, // popfq
                0xac, // lodsb
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();
        let mut t = ScalarState::new(code);
        t.regs[4] = stack + 64;
        t.regs[RSI] = data;
        t.rflags = CF | 0x202;
        t.step(&mut mem).unwrap();
        assert_eq!(read_qword(&mem, stack + 56).unwrap(), CF | 0x202);
        t.rflags = 0x202;
        t.step(&mut mem).unwrap();
        assert_eq!(t.rflags & CF, CF);
        t.step(&mut mem).unwrap();
        assert_eq!(t.regs[0] & 0xff, 0x5a);
        assert_eq!(t.regs[RSI], data + 1);
    }

    #[test]
    fn user_popf_keeps_interrupt_flag_and_popfq_can_write_ac_and_id() {
        const IF: u64 = 1 << 9;
        const AC: u64 = 1 << 18;
        const ID: u64 = 1 << 21;
        let previous = 0x202;
        assert_eq!(previous & IF, IF);
        assert_eq!(apply_popf(previous, 0, 8) & IF, IF);
        assert_eq!(apply_popf(previous, !0, 8) & IF, IF);
        assert_eq!(apply_popf(previous, AC | ID, 8) & (AC | ID), AC | ID);
        assert_eq!(apply_popf(previous, AC | ID, 2) & (AC | ID), 0);

        let code = 0x1_1234_0000;
        let stack = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(stack, page, rw).unwrap();
        mem.write(code, &[0x9d, 0x66, 0x9d]).unwrap(); // popfq; popfw
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();
        mem.write(stack + 64, &0u64.to_le_bytes()).unwrap();
        let mut state = ScalarState::new(code);
        state.regs[4] = stack + 64;
        state.rflags = previous;
        state.step(&mut mem).unwrap();
        assert_eq!(state.rflags & IF, IF);
        mem.write(stack + 72, &(AC | ID).to_le_bytes()).unwrap();
        state.regs[4] = stack + 72;
        state.rip = code;
        state.rflags = previous;
        state.step(&mut mem).unwrap();
        assert_eq!(state.rflags & (AC | ID | IF), AC | ID | IF);
        mem.write(stack + 80, &((AC | ID) as u16).to_le_bytes())
            .unwrap();
        state.regs[4] = stack + 80;
        state.rflags = previous | AC | ID;
        state.step(&mut mem).unwrap();
        assert_eq!(state.rflags & (AC | ID), AC | ID);
        assert_eq!(state.rflags & IF, IF);
    }

    #[test]
    fn cpuid_and_rdtsc_write_the_amd64_profile_and_a_monotonic_timestamp() {
        let mut state = ScalarState::new(0x1_0000);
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
        state.step_scalar(&[0x0f, 0xa2]).unwrap();
        let vendor = crate::cpu_profile::PROCESSOR_IDENTITY.vendor.as_bytes();
        assert_eq!(state.regs[0], 7);
        assert_eq!(
            state.regs[3] as u32,
            u32::from_le_bytes(vendor[0..4].try_into().unwrap())
        );
        assert_eq!(
            state.regs[2] as u32,
            u32::from_le_bytes(vendor[4..8].try_into().unwrap())
        );
        assert_eq!(
            state.regs[1] as u32,
            u32::from_le_bytes(vendor[8..12].try_into().unwrap())
        );
        assert_eq!(state.regs[0] >> 32, 0);
        assert_eq!(state.regs[1] >> 32, 0);
        assert_eq!(state.regs[2] >> 32, 0);
        assert_eq!(state.regs[3] >> 32, 0);
        assert_eq!(state.regs[8], 0x4444_4444_4444_4444);
        assert_eq!(state.rip, 0x1_0002);

        state.regs[0] = 1;
        state.regs[1] = 0;
        state.step_scalar(&[0x0f, 0xa2]).unwrap();
        assert_eq!(
            state.regs[0],
            u64::from(crate::cpu_profile::PROCESSOR_IDENTITY.signature)
        );
        assert_eq!(state.regs[3], 1 << 16);
        let ecx = state.regs[1] as u32;
        let features = state.regs[2] as u32;
        assert_ne!(features & (1 << 0), 0, "fpu");
        assert_ne!(features & (1 << 4), 0, "tsc");
        assert_ne!(features & (1 << 8), 0, "cx8");
        assert_ne!(features & (1 << 15), 0, "cmov");
        assert_eq!(features & (1 << 23), 0, "mmx");
        assert_ne!(features & (1 << 24), 0, "fxsr");
        assert_ne!(features & (1 << 25), 0, "sse");
        assert_ne!(features & (1 << 26), 0, "sse2");
        assert_eq!(ecx & (1 << 0), 0, "sse3");
        assert_ne!(ecx & (1 << 9), 0, "ssse3");
        assert_ne!(ecx & (1 << 19), 0, "sse4.1");
        assert_ne!(ecx & (1 << 20), 0, "sse4.2");
        assert_ne!(ecx & (1 << 23), 0, "popcnt");
        assert_eq!(ecx & (1 << 28), 0, "avx");

        state.regs[0] = 0x8000_0001;
        state.step_scalar(&[0x0f, 0xa2]).unwrap();
        let extended_ecx = state.regs[1] as u32;
        let extended = state.regs[2] as u32;
        assert_ne!(extended_ecx & (1 << 5), 0, "lzcnt");
        assert_ne!(extended & (1 << 20), 0, "nx");
        assert_ne!(extended & (1 << 29), 0, "lm");
        assert_eq!(extended & (1 << 11), 0, "syscall");
        assert_eq!(state.regs[0] >> 32, 0);
        assert_eq!(state.regs[1] >> 32, 0);
        assert_eq!(state.regs[2] >> 32, 0);
        assert_eq!(state.regs[3] >> 32, 0);

        state.tsc.seed_last(0x1_0000_0005);
        state.regs[0] = u64::MAX;
        state.regs[2] = u64::MAX;
        let flags = state.rflags;
        state.step_scalar(&[0x0f, 0x31]).unwrap();
        assert_eq!(state.regs[0], 6);
        assert_eq!(state.regs[2], 1);
        assert_eq!(state.regs[0] >> 32, 0);
        assert_eq!(state.regs[2] >> 32, 0);
        assert_eq!(state.rflags, flags);

        let mut timed = ScalarState::new(0x1_0000);
        timed.step_scalar(&[0x0f, 0x31]).unwrap();
        let first = timed.regs[0] | (timed.regs[2] << 32);
        timed.step_scalar(&[0x0f, 0x31]).unwrap();
        let second = timed.regs[0] | (timed.regs[2] << 32);
        assert!(second > first);
        std::thread::sleep(std::time::Duration::from_millis(2));
        timed.step_scalar(&[0x0f, 0x31]).unwrap();
        let later = timed.regs[0] | (timed.regs[2] << 32);
        assert!(later.saturating_sub(second) > 1_000_000);
    }

    #[test]
    fn bmi1_profile_matches_counts_and_bit_operations() {
        let mut s = ScalarState::new(0);
        s.regs[0] = 7;
        s.step_scalar(&[0x0f, 0xa2]).unwrap();
        assert_eq!(s.regs[3], (1 << 3) | (1 << 6) | (1 << 13));
        assert_eq!(crate::cpu_profile::cpuid_amd64(7, 1), [0; 4]);
        for (input, count, flags) in [(0, 64, CF), (1, 0, ZF), (8, 3, 0)] {
            s.regs[1] = input;
            s.rflags = CF | ZF;
            s.step_scalar(&[0xf3, 0x48, 0x0f, 0xbc, 0xc1]).unwrap();
            assert_eq!((s.regs[0], s.rflags & (CF | ZF)), (count, flags));
        }
        s.regs[1] = 0b1100;
        s.regs[2] = 0x0202;
        for (opcode, expected) in [
            ([0xf0, 0xf2, 0xc2], 0x0202), // ANDN
            ([0xe8, 0xf7, 0xc1], 3),      // BEXTR
            ([0xf8, 0xf3, 0xd9], 4),      // BLSI
            ([0xf8, 0xf3, 0xd1], 7),      // BLSMSK
            ([0xf8, 0xf3, 0xc9], 8),      // BLSR
        ] {
            s.step_scalar(&[0xc4, 0xe2, opcode[0], opcode[1], opcode[2]])
                .unwrap();
            assert_eq!(s.regs[0], expected);
        }
    }

    #[test]
    fn fs_base_and_addr32_repeat_wrap_and_commit_one_element() {
        let page = PAGE_SIZE as u64;
        let code = 0x3_0000_0000;
        let mut m = GuestAddressSpace::new(4);
        let rwx = Permissions {
            read: true,
            write: true,
            execute: true,
        };
        for base in [code, 0x2000, 0x1_ffff_f000, 0x1_0000_0000] {
            m.map_zeroed(base, page, rwx).unwrap();
        }
        m.write(
            code,
            &[
                0x64, 0x67, 0xf3, 0xa4, // addr32 rep movsb from fs:[esi]
                0x64, 0x8a, 0x06, // mov al,fs:[rsi]
                0x64, 0x48, 0x8d, 0x06, // lea rax,[rsi]
            ],
        )
        .unwrap();
        m.write(0x1_ffff_ffff, &[17]).unwrap();
        m.write(0x1_0000_0000, &[29, 42]).unwrap();
        let mut s = ScalarState::new(code);
        s.fs_base = 0x1_0000_0000;
        s.regs[RSI] = u64::MAX;
        s.regs[RDI] = 0x8_0000_2000;
        s.regs[RCX] = 0x2_0000_0002;
        s.step(&mut m).unwrap();
        assert_eq!(
            (s.rip, s.regs[RCX], s.regs[RSI], s.regs[RDI]),
            (code, 1, 0, 0x2001)
        );
        s.step(&mut m).unwrap();
        let mut bytes = [0; 2];
        m.read(0x2000, &mut bytes).unwrap();
        assert_eq!(bytes, [17, 29]);
        assert_eq!(
            (s.rip, s.regs[RCX], s.regs[RSI], s.regs[RDI]),
            (code + 4, 0, 1, 0x2002)
        );
        s.step(&mut m).unwrap();
        assert_eq!(s.regs[0], 42);
        s.step(&mut m).unwrap();
        assert_eq!(s.regs[0], 1);
    }

    #[test]
    fn popcnt_lzcnt_and_crc32_match_sdm_flags_and_residual() {
        let mut s = ScalarState::new(0);
        s.regs[0] = 0;
        s.regs[1] = 0x00f0;
        s.rflags = 0x8d5;
        s.step_scalar(&[0xf3, 0x0f, 0xb8, 0xc1]).unwrap(); // popcnt eax, ecx
        assert_eq!(s.regs[0] as u32, 4);
        assert_eq!(s.rflags & 0x8d5, 0);

        s.regs[0] = 0xffff_ffff;
        s.regs[1] = 0;
        s.step_scalar(&[0xf3, 0x0f, 0xb8, 0xc1]).unwrap();
        assert_eq!(s.regs[0], 0);
        assert_eq!(s.rflags & 0x8d5, 0x40); // ZF

        s.regs[0] = 0;
        s.regs[1] = 0x0000_8000;
        s.rflags = 0;
        s.step_scalar(&[0xf3, 0x0f, 0xbd, 0xc1]).unwrap(); // lzcnt eax, ecx
        assert_eq!(s.regs[0] as u32, 16);
        assert_eq!(s.rflags & (CF | ZF), 0);

        s.regs[1] = 0;
        s.step_scalar(&[0xf3, 0x0f, 0xbd, 0xc1]).unwrap();
        assert_eq!(s.regs[0] as u32, 32);
        assert_eq!(s.rflags & (CF | ZF), CF);

        s.regs[0] = 0xffff_ffff;
        s.regs[1] = 0x31;
        s.step_scalar(&[0xf2, 0x0f, 0x38, 0xf0, 0xc1]).unwrap(); // crc32 eax, cl
        assert_eq!(s.regs[0] as u32, crc32_byte(0xffff_ffff, 0x31));
    }

    #[test]
    fn call_and_ret_commit_the_full_return_address_only_after_stack_access() {
        let code = 0x1_2345_0000;
        let stack = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut memory = GuestAddressSpace::new(3);
        memory.map_zeroed(code, page, rw).unwrap();
        memory.map_zeroed(stack, page, rw).unwrap();
        memory
            .write(code, &[0xe8, 3, 0, 0, 0, 0, 0, 0, 0xc3])
            .unwrap(); // call code+8; ...; ret
        memory
            .protect(
                code,
                page,
                Permissions {
                    execute: true,
                    write: false,
                    ..rw
                },
            )
            .unwrap();
        let mut state = ScalarState::new(code);
        state.regs[4] = stack + page + 4;
        let slot = state.regs[4] - 8;
        memory.write(slot, &[7; 4]).unwrap();
        let before = state.clone();
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::Write(MemoryError::Unmapped(stack + page)))
        );
        assert_eq!(state, before);
        let mut head = [0; 4];
        memory.read(slot, &mut head).unwrap();
        assert_eq!(head, [7; 4]);

        memory.map_zeroed(stack + page, page, rw).unwrap();
        assert_eq!(state.step(&mut memory), Ok(ScalarStep::Advanced));
        assert_eq!((state.rip, state.regs[4]), (code + 8, slot));
        let mut saved = [0; 8];
        memory.read(slot, &mut saved).unwrap();
        assert_eq!(u64::from_le_bytes(saved), code + 5);
        assert_eq!(state.step(&mut memory), Ok(ScalarStep::Returned));
        assert_eq!((state.rip, state.regs[4]), (code + 5, slot + 8));

        state.rip = code + 8;
        state.regs[4] = slot;
        let bad = 0x8000_0000_0000_u64;
        memory.write(slot, &bad.to_le_bytes()).unwrap();
        let before = state.clone();
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::NonCanonicalTarget(bad))
        );
        assert_eq!(state, before);
    }

    #[test]
    fn relative_conditions_check_only_a_taken_target() {
        let mut state = ScalarState::new(0x7fff_ffff_fffc);
        state.rflags |= ZF;
        let before = state.clone();
        assert_eq!(
            state.step_scalar(&[0x74, 4]), // je crosses the canonical boundary
            Err(ScalarStepError::NonCanonicalTarget(0x8000_0000_0002))
        );
        assert_eq!(state, before);
        assert_eq!(state.step_scalar(&[0x75, 4]), Ok(ScalarStep::Advanced));
        assert_eq!(state.rip, 0x7fff_ffff_fffe); // jne not taken
        state.rip = 0x1_2345_0000;
        state.rflags &= !ZF;
        assert_eq!(state.step_scalar(&[0x75, 4]), Ok(ScalarStep::Advanced));
        assert_eq!(state.rip, 0x1_2345_0006);
        assert_eq!(state.step_scalar(&[0x74, 4]), Ok(ScalarStep::Advanced));
        assert_eq!(state.rip, 0x1_2345_0008);
        assert_eq!(state.step_scalar(&[0xeb, 0xfc]), Ok(ScalarStep::Advanced));
        assert_eq!(state.rip, 0x1_2345_0006);
    }

    #[test]
    fn stack_register_aliases_and_leave_commit_in_architectural_order() {
        let code = 0x1_9012_0000;
        let stack = 0x2_9012_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut memory = GuestAddressSpace::new(2);
        memory.map_zeroed(code, page, rw).unwrap();
        memory.map_zeroed(stack, page, rw).unwrap();
        memory.write(code, &[0x54, 0x5c, 0xc9]).unwrap(); // push rsp; pop rsp; leave
        memory
            .protect(
                code,
                page,
                Permissions {
                    execute: true,
                    write: false,
                    ..rw
                },
            )
            .unwrap();
        let mut state = ScalarState::new(code);
        state.rflags = 0x246;
        let initial_sp = stack + page;
        state.regs[RSP] = initial_sp;
        assert_eq!(state.step(&mut memory), Ok(ScalarStep::Advanced));
        let sp = initial_sp - 8;
        assert_eq!(state.regs[RSP], sp);
        assert_eq!(read_qword(&memory, sp).unwrap(), initial_sp);

        let replacement_sp = stack + 64;
        memory.write(sp, &replacement_sp.to_le_bytes()).unwrap();
        assert_eq!(state.step(&mut memory), Ok(ScalarStep::Advanced));
        assert_eq!(state.regs[RSP], replacement_sp);
        state.regs[RBP] = stack - 8;
        let before = state.clone();
        assert_eq!(
            state.step(&mut memory),
            Err(ScalarStepError::Read(MemoryError::Unmapped(stack - 8)))
        );
        assert_eq!(state, before);
        let frame = stack + 128;
        let parent = 0x3_0000_1000_u64;
        memory.write(frame, &parent.to_le_bytes()).unwrap();
        state.regs[RBP] = frame;
        assert_eq!(state.step(&mut memory), Ok(ScalarStep::Advanced));
        assert_eq!((state.regs[RSP], state.regs[RBP]), (frame + 8, parent));
        assert_eq!((state.rip, state.rflags), (code + 3, 0x246));
    }

    #[test]
    fn indirect_call_and_jump_read_guest_targets_without_eager_instruction_fetch() {
        let code = 0x1_8000_0000;
        let page = PAGE_SIZE as u64;
        let iat = code + page;
        let stack = 0x2_8000_0000;
        let library = 0x3_8000_0000_u64;
        let three_byte_call = code + 14;
        let rx = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(4);
        space.map_zeroed(code, 2 * page, rw).unwrap();
        space.map_zeroed(stack, page, rw).unwrap();
        space.map_zeroed(library, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0xff, 0x15, 0xfa, 0x0f, 0, 0, // call [rip+0xffa]
                    0xff, 0xe0, // jmp rax
                    0xff, 0x25, 0xf2, 0x0f, 0, 0, // jmp [rip+0xff2]
                    0xff, 0x14, 0x24, // call [rsp]
                ],
            )
            .unwrap();
        space.write(iat, &library.to_le_bytes()).unwrap();
        space.write(library, &[0xc3]).unwrap(); // ret
        space.protect(code, page, rx).unwrap();
        space.protect(iat, page, Permissions::default()).unwrap();

        let mut state = ScalarState::new(code);
        let sp = stack + page - 16;
        state.regs[RSP] = sp;
        let before = state.clone();
        space.write(sp - 8, &[7; 8]).unwrap();
        assert_eq!(
            state.step(&mut space),
            Err(ScalarStepError::Read(MemoryError::PermissionDenied {
                address: iat,
                access: Access::Read,
            }))
        );
        assert_eq!(state, before);
        assert_eq!(
            read_qword(&space, sp - 8).unwrap(),
            u64::from_le_bytes([7; 8])
        );

        space
            .protect(
                iat,
                page,
                Permissions {
                    execute: false,
                    ..rx
                },
            )
            .unwrap();
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!((state.rip, state.regs[RSP]), (library, sp - 8));
        assert_eq!(read_qword(&space, sp - 8).unwrap(), code + 6);
        assert_eq!(
            state.step(&mut space),
            Err(ScalarStepError::Fetch(MemoryError::PermissionDenied {
                address: library,
                access: Access::Execute,
            }))
        );
        assert_eq!((state.rip, state.regs[RSP]), (library, sp - 8));

        space.protect(library, page, rx).unwrap();
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Returned));
        assert_eq!((state.rip, state.regs[RSP]), (code + 6, sp));
        state.regs[0] = code + 8;
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!((state.rip, state.regs[RSP]), (code + 8, sp));
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!((state.rip, state.regs[RSP]), (library, sp));

        state.rip = three_byte_call;
        space.write(sp, &library.to_le_bytes()).unwrap();
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!((state.rip, state.regs[RSP]), (library, sp - 8));
        assert_eq!(read_qword(&space, sp - 8).unwrap(), three_byte_call + 3);
        assert_eq!(read_qword(&space, sp).unwrap(), library);
    }

    #[test]
    fn incomplete_invalid_and_unsupported_steps_do_not_commit() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.regs[0] = 0x2_0000_0000;
        let before = s.clone();
        assert_eq!(
            s.step_scalar(&[0x49, 0xb8, 0x01]),
            Err(ScalarStepError::Incomplete)
        );
        assert_eq!(s, before);
        assert_eq!(
            s.step_scalar(&[0x48, 0x8d, 0xc0]),
            Err(ScalarStepError::InvalidEncoding)
        );
        assert_eq!(s, before);
        assert_eq!(
            s.step_scalar(&[0x48, 0x8b, 0x00]),
            Err(ScalarStepError::Unsupported(Code::Mov_r64_rm64))
        );
        assert_eq!(s, before);
        assert_eq!(
            s.step_scalar(&[0xf4]),
            Err(ScalarStepError::Unsupported(Code::Hlt))
        );
        assert_eq!(s, before);
    }

    #[test]
    fn extended_integer_alu_and_unary_operations_follow_architectural_flags() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.regs[0] = 0x0f0f;
        s.rflags = CF | OF | AF | 0x202;
        s.step_scalar(&[0x48, 0x83, 0xc8, 0x30]).unwrap(); // or rax, 0x30
        assert_eq!(s.regs[0], 0x0f3f);
        assert_eq!(s.rflags, AF | PF | 0x202);

        // adc rax, rcx with CF=1 across 64-bit wrap
        s.regs[0] = u64::MAX;
        s.regs[1] = 0;
        s.rflags = CF | 0x202;
        s.step_scalar(&[0x48, 0x11, 0xc8]).unwrap(); // adc rax, rcx
        assert_eq!(s.regs[0], 0);
        assert_eq!(s.rflags, CF | AF | PF | ZF | 0x202);

        // sbb rax, rcx with CF=1 causing signed overflow (i64::MIN - 0 - 1)
        s.regs[0] = 1 << 63;
        s.regs[1] = 0;
        s.rflags = CF | 0x202;
        s.step_scalar(&[0x48, 0x19, 0xc8]).unwrap(); // sbb rax, rcx
        assert_eq!(s.regs[0], i64::MAX as u64);
        assert_eq!(s.rflags, OF | AF | PF | 0x202);

        // inc/dec preserve CF
        s.regs[0] = u64::MAX;
        s.rflags = CF | 0x202;
        s.step_scalar(&[0x48, 0xff, 0xc0]).unwrap(); // inc rax
        assert_eq!(s.regs[0], 0);
        assert_eq!(s.rflags, CF | AF | PF | ZF | 0x202);
        s.rflags = 0x202;
        s.step_scalar(&[0x48, 0xff, 0xc8]).unwrap(); // dec rax
        assert_eq!(s.regs[0], u64::MAX);
        assert_eq!(s.rflags, AF | PF | SF | 0x202);

        // neg 0 clears CF; neg i64::MIN sets CF and OF
        s.regs[0] = 0;
        s.rflags = CF | OF | 0x202;
        s.step_scalar(&[0x48, 0xf7, 0xd8]).unwrap(); // neg rax
        assert_eq!(s.regs[0], 0);
        assert_eq!(s.rflags, PF | ZF | 0x202);
        s.regs[0] = 1 << 63;
        s.step_scalar(&[0x48, 0xf7, 0xd8]).unwrap(); // neg rax
        assert_eq!(s.regs[0], 1 << 63);
        assert_eq!(s.rflags, CF | OF | PF | SF | 0x202);

        // not preserves all flags
        let saved_flags = s.rflags;
        s.step_scalar(&[0x48, 0xf7, 0xd0]).unwrap(); // not rax
        assert_eq!(s.regs[0], i64::MAX as u64);
        assert_eq!(s.rflags, saved_flags);
    }

    #[test]
    fn shifts_and_rotates_cover_all_widths_and_count_masking() {
        let mut s = ScalarState::new(0x1_1234_0000);
        s.regs[0] = 0x8000_0001;
        s.rflags = 0x202;
        s.step_scalar(&[0xd1, 0xe0]).unwrap(); // shl eax, 1
        assert_eq!(s.regs[0], 2);
        assert_eq!(s.rflags, CF | OF | 0x202);

        s.regs[0] = 0x8000_0001;
        s.rflags = 0x202;
        s.step_scalar(&[0xd1, 0xe8]).unwrap(); // shr eax, 1
        assert_eq!(s.regs[0], 0x4000_0000);
        assert_eq!(s.rflags, CF | OF | PF | 0x202);

        s.regs[0] = 0x8000_0001;
        s.rflags = OF | 0x202;
        s.step_scalar(&[0xd1, 0xf8]).unwrap(); // sar eax, 1
        assert_eq!(s.regs[0], 0xc000_0000);
        assert_eq!(s.rflags, CF | SF | PF | 0x202);

        // 8-bit rol/ror and masked count = 0 preserving flags
        s.regs[0] = 0x81;
        s.regs[1] = 32; // cl = 32 -> masked 0 for 8-bit
        s.rflags = OF | ZF | 0x202;
        s.step_scalar(&[0xd2, 0xc0]).unwrap(); // rol al, cl
        assert_eq!((s.regs[0], s.rflags), (0x81, OF | ZF | 0x202));
        s.step_scalar(&[0xd0, 0xc8]).unwrap(); // ror al, 1
        assert_eq!(s.regs[0], 0xc0);
        assert_eq!(s.rflags, CF | ZF | 0x202);
    }

    // spec: EXEC-CORE-3
    #[test]
    fn extension_bswap_xchg_nop_test_and_imul_cover_memory_and_immediate_forms() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(data, &0xffff_ffff_80fe_u64.to_le_bytes())
            .unwrap();
        mem.write(
            code,
            &[
                0x0f, 0xb6, 0x01, // movzx eax, byte [rcx]
                0x48, 0x0f, 0xbe, 0x01, // movsx rax, byte [rcx]
                0x66, 0x98, // cbw
                0x98, // cwde
                0x48, 0x98, // cdqe
                0x48, 0x99, // cqo
                0x0f, 0xc8, // bswap eax
                0x66, 0x0f, 0xc8, // bswap ax
                0x48, 0x0f, 0xc8, // bswap rax
                0x90, // nop
                0x48, 0x6b, 0x01, 0x03, // imul rax, qword [rcx], 3
                0x48, 0xa9, 0x02, 0x00, 0x00, 0x00, // test rax, 2
                0x48, 0x87, 0x01, // xchg [rcx], rax
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[0] = u64::MAX;
        s.regs[1] = data;
        s.step(&mut mem).unwrap(); // movzx eax, byte [rcx] (0xfe)
        assert_eq!(s.regs[0], 0xfe);
        s.step(&mut mem).unwrap(); // movsx rax, byte [rcx] (-2)
        assert_eq!(s.regs[0], u64::MAX - 1);
        s.regs[0] = 0x1234_5678_0000_0080;
        s.step(&mut mem).unwrap(); // cbw
        assert_eq!(s.regs[0], 0x1234_5678_0000_ff80);
        s.step(&mut mem).unwrap(); // cwde (zeroes upper 32)
        assert_eq!(s.regs[0], 0xffff_ff80);
        s.step(&mut mem).unwrap(); // cdqe
        assert_eq!(s.regs[0], 0xffff_ffff_ffff_ff80);
        s.step(&mut mem).unwrap(); // cqo
        assert_eq!(s.regs[2], u64::MAX);
        s.regs[0] = 0x1122_3344_5566_7788;
        s.step(&mut mem).unwrap(); // bswap eax
        assert_eq!(s.regs[0], 0x8877_6655);
        s.regs[0] = 0x1122_3344_5566_7788;
        s.step(&mut mem).unwrap(); // bswap ax
        assert_eq!(s.regs[0], 0x1122_3344_5566_0000);
        s.step(&mut mem).unwrap(); // bswap rax
        assert_eq!(s.regs[0], 0x0000_6655_4433_2211);
        s.step(&mut mem).unwrap(); // nop
        assert_eq!(s.regs[0], 0x0000_6655_4433_2211);
        mem.write(data, &10_u64.to_le_bytes()).unwrap();
        s.step(&mut mem).unwrap(); // imul rax, qword [rcx], 3
        assert_eq!(s.regs[0], 30);
        s.step(&mut mem).unwrap(); // test rax, 2
        assert_eq!(s.rflags & ZF, 0);
        s.regs[0] = 99;
        s.step(&mut mem).unwrap(); // xchg [rcx], rax
        assert_eq!(s.regs[0], 10);
        assert_eq!(read_qword(&mem, data).unwrap(), 99);
    }

    #[test]
    fn full_condition_codes_for_jcc_setcc_and_cmovcc_check_memory_operands() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(
            code,
            &[
                0x7f, 0x02, // jg +2
                0x90, 0x90, // skipped
                0x0f, 0x9f, 0x01, // setg byte [rcx]
                0x48, 0x0f, 0x44, 0x01, // cmove rax, qword [rcx]
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[0] = 0x1234;
        s.regs[1] = data;
        s.rflags = 0x202; // ZF=0, SF=0, OF=0 -> G is true, E is false
        s.step(&mut mem).unwrap(); // jg taken
        assert_eq!(s.rip, code + 4);
        s.step(&mut mem).unwrap(); // setg byte [rcx]
        let mut b = [0u8; 1];
        mem.read(data, &mut b).unwrap();
        assert_eq!(b[0], 1);

        // CMOVcc with false condition MUST still check memory operand
        s.regs[1] = data + page; // unmapped
        let before = s.clone();
        assert_eq!(
            s.step(&mut mem),
            Err(ScalarStepError::Read(MemoryError::Unmapped(data + page)))
        );
        assert_eq!(s, before);

        // When readable and false, 64-bit CMOVcc retains destination
        s.regs[1] = data;
        s.step(&mut mem).unwrap();
        assert_eq!(s.regs[0], 0x1234);
    }

    #[test]
    fn gs_base_applies_to_dereferences_and_is_ignored_by_lea() {
        let code = 0x1_1234_0000;
        let teb = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(teb, page, rw).unwrap();
        mem.write(teb + 0x30, &teb.to_le_bytes()).unwrap();
        mem.write(
            code,
            &[
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0, 0, 0, // mov rax, gs:[0x30]
                0x65, 0x48, 0x8d, 0x14, 0x25, 0x30, 0, 0, 0, // lea rdx, gs:[0x30]
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        // A zero base reaches ordinary page checks.
        let before = s.clone();
        assert_eq!(
            s.step(&mut mem),
            Err(ScalarStepError::Read(MemoryError::Unmapped(0x30)))
        );
        assert_eq!(s, before);

        s.gs_base = teb;
        s.step(&mut mem).unwrap();
        assert_eq!(s.regs[0], teb);
        s.step(&mut mem).unwrap();
        assert_eq!(s.regs[2], 0x30);
    }

    #[test]
    fn stack_immediates_memory_push_pop_and_ret_imm16_preserve_transactional_order() {
        let code = 0x1_1234_0000;
        let stack = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(stack, page, rw).unwrap();
        mem.write(
            code,
            &[
                0x6a, 0xfe, // push -2
                0x68, 0x78, 0x56, 0x34, 0x80, // push -0x7fcba988 (sign-extended)
                0xff, 0x34, 0x24, // push qword [rsp]
                0x8f, 0x04, 0x24, // pop qword [rsp] (post-increment rsp)
                0xc2, 0x10, 0x00, // ret 0x10
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        let top = stack + page;
        s.regs[RSP] = top;
        s.step(&mut mem).unwrap(); // push -2
        assert_eq!(s.regs[RSP], top - 8);
        assert_eq!(read_qword(&mem, top - 8).unwrap(), (-2_i64) as u64);

        s.step(&mut mem).unwrap(); // push imm32
        assert_eq!(s.regs[RSP], top - 16);
        assert_eq!(read_qword(&mem, top - 16).unwrap(), 0xffff_ffff_8034_5678);

        s.step(&mut mem).unwrap(); // push qword [rsp]
        assert_eq!(s.regs[RSP], top - 24);
        assert_eq!(read_qword(&mem, top - 24).unwrap(), 0xffff_ffff_8034_5678);

        // Overwrite top-24 with a marker and verify pop [rsp] writes to top-16 (post-increment).
        mem.write(top - 24, &0x1122_3344_5566_7788_u64.to_le_bytes())
            .unwrap();
        s.step(&mut mem).unwrap(); // pop qword [rsp]
        assert_eq!(s.regs[RSP], top - 16);
        assert_eq!(read_qword(&mem, top - 16).unwrap(), 0x1122_3344_5566_7788);

        // ret 0x10 pops return address and adds 0x10 to RSP.
        mem.write(top - 16, &code.to_le_bytes()).unwrap();
        assert_eq!(s.step(&mut mem), Ok(ScalarStep::Returned));
        assert_eq!(s.rip, code);
        assert_eq!(s.regs[RSP], top + 8);
    }

    #[test]
    fn single_operand_mul_imul_div_idiv_cover_widths_and_divide_errors() {
        let mut s = ScalarState::new(0x1_1234_0000);
        // mul rcx (64-bit)
        s.regs[0] = 0x1_0000_0000;
        s.regs[1] = 0x2_0000_0000;
        s.rflags = ZF | 0x202;
        s.step_scalar(&[0x48, 0xf7, 0xe1]).unwrap(); // mul rcx
        assert_eq!((s.regs[0], s.regs[2]), (0, 2));
        assert_eq!(s.rflags, CF | OF | ZF | 0x202);

        // imul cl (8-bit, preserves upper 48 bits of RAX)
        s.regs[0] = 0xdead_beef_0000_00f6; // al = -10
        s.regs[1] = 3;
        s.rflags = CF | OF | 0x202;
        s.step_scalar(&[0xf6, 0xe9]).unwrap(); // imul cl
        assert_eq!(s.regs[0], 0xdead_beef_0000_ffe2); // -30 fits in i8 -> CF=OF=0
        assert_eq!(s.rflags, 0x202);

        // div ecx (32-bit, zero-extends RAX and RDX)
        s.regs[0] = 0xaaaa_0000_0000_0017; // eax = 23
        s.regs[2] = 0xbbbb_0000_0000_0000; // edx = 0
        s.regs[1] = 5;
        s.step_scalar(&[0xf7, 0xf1]).unwrap(); // div ecx
        assert_eq!((s.regs[0], s.regs[2]), (4, 3));

        // idiv rcx (64-bit negative dividend)
        s.regs[0] = (-23_i64) as u64;
        s.regs[2] = u64::MAX; // sign-extended -23
        s.regs[1] = 5;
        s.step_scalar(&[0x48, 0xf7, 0xf9]).unwrap(); // idiv rcx
        assert_eq!((s.regs[0] as i64, s.regs[2] as i64), (-4, -3));

        // Divide by zero and i128::MIN / -1 overflow do not commit state.
        s.regs[1] = 0;
        let before = s.clone();
        assert_eq!(
            s.step_scalar(&[0x48, 0xf7, 0xf9]),
            Err(ScalarStepError::DivideError)
        );
        assert_eq!(s, before);

        s.regs[0] = 0;
        s.regs[2] = 1 << 63;
        s.regs[1] = u64::MAX;
        let before = s.clone();
        assert_eq!(
            s.step_scalar(&[0x48, 0xf7, 0xf9]),
            Err(ScalarStepError::IntegerOverflow)
        );
        assert_eq!(s, before);
    }

    #[test]
    fn bit_test_and_bit_scan_honor_signed_memory_offsets_and_zero_source() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(data + 8, &0x0000_0000_0000_0000_u64.to_le_bytes())
            .unwrap();
        mem.write(
            code,
            &[
                0x48, 0x0f, 0xab,
                0x01, // bts qword [rcx], rax (signed offset -1 -> previous qword bit 63)
                0x48, 0x0f, 0xa3, 0x01, // bt qword [rcx], rax
                0x48, 0x0f, 0xb3, 0x01, // btr qword [rcx], rax
                0x48, 0x0f, 0xba, 0x39,
                0x41, // btc qword [rcx], 65 (imm8 mod 64 = bit 1 at [rcx])
                0x48, 0x0f, 0xbc, 0xd0, // bsf rdx, rax
                0x48, 0x0f, 0xbd, 0xd8, // bsr rbx, rax
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[1] = data + 16; // rcx points to qword #2
        s.regs[0] = (-1_i64) as u64; // bit -1 -> qword #1 bit 63
        s.step(&mut mem).unwrap(); // bts
        assert_eq!(s.rflags & CF, 0);
        assert_eq!(read_qword(&mem, data + 8).unwrap(), 1 << 63);

        s.step(&mut mem).unwrap(); // bt
        assert_eq!(s.rflags & CF, CF);

        s.step(&mut mem).unwrap(); // btr
        assert_eq!(s.rflags & CF, CF);
        assert_eq!(read_qword(&mem, data + 8).unwrap(), 0);

        s.step(&mut mem).unwrap(); // btc qword [rcx], 65 -> bit 1 of qword #2
        assert_eq!(s.rflags & CF, 0);
        assert_eq!(read_qword(&mem, data + 16).unwrap(), 2);

        // bsf/bsr on 0x18 (bits 3 and 4)
        s.regs[0] = 0x18;
        s.step(&mut mem).unwrap(); // bsf rdx, rax
        assert_eq!((s.regs[2], s.rflags & ZF), (3, 0));
        s.step(&mut mem).unwrap(); // bsr rbx, rax
        assert_eq!((s.regs[3], s.rflags & ZF), (4, 0));

        // bsf on zero sets ZF=1 and leaves destination unchanged
        s.regs[0] = 0;
        s.regs[2] = 0x1234_5678;
        s.step_scalar(&[0x48, 0x0f, 0xbc, 0xd0]).unwrap();
        assert_eq!((s.regs[2], s.rflags & ZF), (0x1234_5678, ZF));
    }

    #[test]
    fn flag_control_and_repeated_string_ops_step_one_element_at_a_time() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(data, b"abcX").unwrap();
        mem.write(
            code,
            &[
                0xf9, // stc
                0xf5, // cmc
                0xf8, // clc
                0xfd, // std
                0xfc, // cld
                0xf3, 0xa4, // rep movsb
                0xf3, 0xab, // rep stosd
                0xf2, 0xae, // repne scasb
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        s.step(&mut mem).unwrap(); // stc
        assert_eq!(s.rflags & CF, CF);
        s.step(&mut mem).unwrap(); // cmc
        assert_eq!(s.rflags & CF, 0);
        s.rflags |= CF;
        s.step(&mut mem).unwrap(); // clc
        assert_eq!(s.rflags & CF, 0);
        s.step(&mut mem).unwrap(); // std
        assert_eq!(s.rflags & DF, DF);
        s.step(&mut mem).unwrap(); // cld
        assert_eq!(s.rflags & DF, 0);

        // rep movsb 4 bytes: steps 4 times, advancing RIP only on final step.
        s.regs[RSI] = data;
        s.regs[RDI] = data + 0x10;
        s.regs[RCX] = 4;
        let rep_movsb_ip = s.rip;
        for rem in [3, 2, 1] {
            s.step(&mut mem).unwrap();
            assert_eq!((s.regs[RCX], s.rip), (rem, rep_movsb_ip));
        }
        s.step(&mut mem).unwrap();
        assert_eq!((s.regs[RCX], s.rip), (0, rep_movsb_ip + 2));
        let mut copied = [0u8; 4];
        mem.read(data + 0x10, &mut copied).unwrap();
        assert_eq!(&copied, b"abcX");

        // rep stosd with RCX = 0 advances immediately without touching memory.
        s.regs[RDI] = data + page; // unmapped, must not be accessed when RCX == 0
        s.regs[RCX] = 0;
        let rep_stosd_ip = s.rip;
        s.step(&mut mem).unwrap();
        assert_eq!(s.rip, rep_stosd_ip + 2);

        // repne scasb scanning for 'X' in "abcX" stops on 4th byte with ZF=1.
        s.regs[0] = u64::from(b'X');
        s.regs[RDI] = data + 0x10;
        s.regs[RCX] = 10;
        let repne_scasb_ip = s.rip;
        for _ in 0..3 {
            s.step(&mut mem).unwrap();
            assert_eq!(s.rip, repne_scasb_ip);
        }
        s.step(&mut mem).unwrap();
        assert_eq!(s.rip, repne_scasb_ip + 2);
        assert_eq!(s.regs[RCX], 6);
        assert_eq!(s.regs[RDI], data + 0x14);
        assert_ne!(s.rflags & ZF, 0);
    }

    #[test]
    fn lock_alu_unary_bit_modify_xchg_xadd_and_fences_commit_transactionally() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(data, &10_u64.to_le_bytes()).unwrap();
        mem.write(
            code,
            &[
                0xf0, 0x48, 0x83, 0x01, 0x05, // lock add qword [rcx], 5
                0xf0, 0x48, 0xff, 0x01, // lock inc qword [rcx]
                0xf0, 0x48, 0x0f, 0xab, 0x01, // lock bts qword [rcx], rax
                0xf0, 0x48, 0x0f, 0xb3, 0x01, // lock btr qword [rcx], rax
                0xf0, 0x48, 0x0f, 0xbb, 0x01, // lock btc qword [rcx], rax
                0xf0, 0x48, 0x87, 0x01, // lock xchg [rcx], rax
                0xf0, 0x48, 0x0f, 0xc1, 0x01, // lock xadd [rcx], rax
                0x0f, 0xc1, 0xc0, // xadd eax, eax
                0xf3, 0x90, // pause
                0x0f, 0xae, 0xe8, // lfence
                0x0f, 0xae, 0xf0, // mfence
                0x0f, 0xae, 0xf8, // sfence
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[1] = data;
        s.regs[0] = 8; // bit 8 (0x100)

        // Read-only memory rejects lock add before committing state.
        mem.protect(data, page, Permissions { write: false, ..rw })
            .unwrap();
        let before = s.clone();
        assert_eq!(
            s.step(&mut mem),
            Err(ScalarStepError::Write(MemoryError::PermissionDenied {
                address: data,
                access: Access::Write,
            }))
        );
        assert_eq!(s, before);

        mem.protect(data, page, rw).unwrap();
        s.step(&mut mem).unwrap(); // lock add -> 15
        assert_eq!(read_qword(&mem, data).unwrap(), 15);
        s.step(&mut mem).unwrap(); // lock inc -> 16
        assert_eq!(read_qword(&mem, data).unwrap(), 16);
        s.step(&mut mem).unwrap(); // lock bts bit 8 -> 16 | 256 = 272, CF=0
        assert_eq!((read_qword(&mem, data).unwrap(), s.rflags & CF), (272, 0));
        s.step(&mut mem).unwrap(); // lock btr bit 8 -> 16, CF=1
        assert_eq!((read_qword(&mem, data).unwrap(), s.rflags & CF), (16, CF));
        s.step(&mut mem).unwrap(); // lock btc bit 8 -> 272, CF=0
        assert_eq!((read_qword(&mem, data).unwrap(), s.rflags & CF), (272, 0));
        s.regs[0] = 40;
        s.step(&mut mem).unwrap(); // lock xchg -> [data]=40, rax=272
        assert_eq!((read_qword(&mem, data).unwrap(), s.regs[0]), (40, 272));

        // lock xadd on read-only memory commits neither memory nor register.
        mem.protect(data, page, Permissions { write: false, ..rw })
            .unwrap();
        let before = s.clone();
        assert_eq!(
            s.step(&mut mem),
            Err(ScalarStepError::Write(MemoryError::PermissionDenied {
                address: data,
                access: Access::Write,
            }))
        );
        assert_eq!(s, before);

        mem.protect(data, page, rw).unwrap();
        s.regs[0] = 7;
        s.step(&mut mem).unwrap(); // lock xadd -> [data]=47, rax=40
        assert_eq!((read_qword(&mem, data).unwrap(), s.regs[0]), (47, 40));

        // xadd eax, eax doubles eax and zeroes upper 32 bits.
        s.regs[0] = 0xffff_ffff_0000_0015;
        s.step(&mut mem).unwrap();
        assert_eq!(s.regs[0], 0x2a);

        // pause, lfence, mfence, sfence preserve registers and flags while advancing RIP.
        let saved_regs = s.regs;
        let saved_flags = s.rflags;
        for len in [2u64, 3, 3, 3] {
            let next = s.rip + len;
            assert_eq!(s.step(&mut mem), Ok(ScalarStep::Advanced));
            assert_eq!((s.rip, s.regs, s.rflags), (next, saved_regs, saved_flags));
        }
    }

    #[test]
    fn cmpxchg_cmpxchg8b_and_cmpxchg16b_honor_match_mismatch_permissions_and_alignment() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(
            code,
            &[
                0xf0, 0x0f, 0xb1, 0x11, // lock cmpxchg dword [rcx], edx
                0xf0, 0x48, 0x0f, 0xb1, 0x11, // lock cmpxchg qword [rcx], rdx
                0xf0, 0x41, 0x0f, 0xc7, 0x08, // lock cmpxchg8b qword [r8]
                0xf0, 0x49, 0x0f, 0xc7, 0x08, // lock cmpxchg16b oword [r8]
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[1] = data;

        // 32-bit CMPXCHG match: stores edx, sets ZF=1, preserves upper 32 bits of RAX.
        mem.write(data, &0x1122_3344_u32.to_le_bytes()).unwrap();
        s.regs[0] = 0xabcd_0000_1122_3344;
        s.regs[2] = 0x5566_7788;
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, ZF);
        assert_eq!(s.regs[0], 0xabcd_0000_1122_3344);
        let mut d32 = [0u8; 4];
        mem.read(data, &mut d32).unwrap();
        assert_eq!(u32::from_le_bytes(d32), 0x5566_7788);

        // 32-bit CMPXCHG mismatch on read-only page faults before modifying RAX.
        s.rip = code;
        s.regs[0] = 0xabcd_0000_9999_9999;
        mem.protect(data, page, Permissions { write: false, ..rw })
            .unwrap();
        let before = s.clone();
        assert_eq!(
            s.step(&mut mem),
            Err(ScalarStepError::Write(MemoryError::PermissionDenied {
                address: data,
                access: Access::Write,
            }))
        );
        assert_eq!(s, before);

        // 32-bit CMPXCHG mismatch on writable page clears ZF and zero-extends EAX into RAX.
        mem.protect(data, page, rw).unwrap();
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, 0);
        assert_eq!(s.regs[0], 0x5566_7788);

        // 64-bit CMPXCHG match.
        mem.write(data, &0x0102_0304_0506_0708_u64.to_le_bytes())
            .unwrap();
        s.regs[0] = 0x0102_0304_0506_0708;
        s.regs[2] = 0x1112_1314_1516_1718;
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, ZF);
        assert_eq!(read_qword(&mem, data).unwrap(), 0x1112_1314_1516_1718);

        // CMPXCHG8B match then mismatch.
        let cmpxchg8b_ip = s.rip;
        s.regs[8] = data + 16;
        mem.write(data + 16, &0x2222_2222_1111_1111_u64.to_le_bytes())
            .unwrap();
        s.regs[0] = 0xaaaa_0000_1111_1111; // eax
        s.regs[2] = 0xbbbb_0000_2222_2222; // edx
        s.regs[3] = 0x3333_3333; // ebx
        s.regs[1] = 0x4444_4444; // ecx
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, ZF);
        assert_eq!(read_qword(&mem, data + 16).unwrap(), 0x4444_4444_3333_3333);

        s.rip = cmpxchg8b_ip;
        s.regs[0] = 0xffff_0000_0000_0000;
        s.regs[2] = 0xffff_0000_0000_0000;
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, 0);
        assert_eq!((s.regs[0], s.regs[2]), (0x3333_3333, 0x4444_4444));

        // CMPXCHG16B requires 16-byte alignment.
        let cmpxchg16b_ip = s.rip;
        s.regs[8] = data + 8; // misaligned
        let before = s.clone();
        assert_eq!(
            s.step(&mut mem),
            Err(ScalarStepError::MisalignedSimd(data + 8))
        );
        assert_eq!(s, before);

        // CMPXCHG16B match and mismatch on 16-byte aligned address.
        s.regs[8] = data + 32;
        mem.write(data + 32, &0x1111_2222_3333_4444_u64.to_le_bytes())
            .unwrap();
        mem.write(data + 40, &0x5555_6666_7777_8888_u64.to_le_bytes())
            .unwrap();
        s.regs[0] = 0x1111_2222_3333_4444; // rax
        s.regs[2] = 0x5555_6666_7777_8888; // rdx
        s.regs[3] = 0xaaaa_bbbb_cccc_dddd; // rbx
        s.regs[1] = 0xeeee_ffff_0000_1111; // rcx
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, ZF);
        assert_eq!(read_qword(&mem, data + 32).unwrap(), 0xaaaa_bbbb_cccc_dddd);
        assert_eq!(read_qword(&mem, data + 40).unwrap(), 0xeeee_ffff_0000_1111);

        s.rip = cmpxchg16b_ip;
        s.regs[0] = 0;
        s.regs[2] = 0;
        s.step(&mut mem).unwrap();
        assert_eq!(s.rflags & ZF, 0);
        assert_eq!(
            (s.regs[0], s.regs[2]),
            (0xaaaa_bbbb_cccc_dddd, 0xeeee_ffff_0000_1111)
        );
    }

    #[test]
    fn x87_high_address_arithmetic_restore_and_fault_retry() {
        let pc = 0x1_0000_0000;
        let data = 0x2_0000_0000;
        let mut mem = GuestAddressSpace::new(4);
        for addr in [pc, data] {
            mem.map_zeroed(
                addr,
                PAGE_SIZE as u64,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        }
        // fld qword [r8]; fld1; faddp; fxsave [rdx]; fninit; fxrstor [rdx]; fstp qword [r9]
        mem.write(
            pc,
            &[
                0x41, 0xdd, 0x00, 0xd9, 0xe8, 0xde, 0xc1, 0x0f, 0xae, 0x02, 0xdb, 0xe3, 0x0f, 0xae,
                0x0a, 0x41, 0xdd, 0x19,
            ],
        )
        .unwrap();
        mem.write(data, &2.5f64.to_le_bytes()).unwrap();
        let mut state = ScalarState::new(pc);
        state.regs[8] = data;
        state.regs[2] = data + 16;
        state.regs[9] = data + PAGE_SIZE as u64;
        for _ in 0..6 {
            state.step(&mut mem).unwrap();
        }
        let before = state.clone();
        assert!(matches!(
            state.step(&mut mem),
            Err(ScalarStepError::Write(_))
        ));
        assert_eq!(state, before);
        state.regs[9] = data + 8;
        state.step(&mut mem).unwrap();
        let mut bytes = [0; 8];
        mem.read(data + 8, &mut bytes).unwrap();
        assert_eq!(f64::from_le_bytes(bytes), 3.5);
        assert_eq!(state.x87_tag, 0xffff);
    }

    fn operand_page() -> GuestAddressSpace {
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(
            0x1000,
            PAGE_SIZE as u64,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        mem
    }

    #[test]
    fn fxsave_preserves_software_bytes_but_requires_full_writable_operand() {
        let mut mem = operand_page();
        let mut state = ScalarState::new(0);
        state.regs[0] = 0x1000;
        state.xmm[15] = [0x33; 16];
        mem.write(0x1000, &[0xa5; 512]).unwrap();
        let save = decode(0, &[0x48, 0x0f, 0xae, 0x00]).unwrap();
        state.execute(&save, Some(&mut mem)).unwrap();
        let mut image = [0; 512];
        mem.read(0x1000, &mut image).unwrap();
        assert_eq!(&image[28..32], &0xffffu32.to_le_bytes());
        assert_eq!(&image[400..416], &state.xmm[15]);
        assert_eq!(&image[464..], &[0xa5; 48]);

        // Only the software tail falls on the read-only page.
        mem.map_zeroed(
            0x2000,
            PAGE_SIZE as u64,
            Permissions {
                read: true,
                ..Default::default()
            },
        )
        .unwrap();
        state.regs[0] = 0x2000 - 464;
        let before = state.clone();
        let save = decode(state.rip, &[0x0f, 0xae, 0x00]).unwrap();
        assert_eq!(
            state.execute(&save, Some(&mut mem)),
            Err(ScalarStepError::Write(MemoryError::PermissionDenied {
                address: 0x2000,
                access: Access::Write
            }))
        );
        assert_eq!(state, before);
        mem.read(state.regs[0], &mut image).unwrap();
        assert_eq!(image, [0; 512]);
    }

    #[test]
    fn fx_alignment_and_reserved_mxcsr_fault_before_committing_state() {
        let mut mem = operand_page();
        let mut state = ScalarState::new(0);
        state.xmm[15] = [0x55; 16];
        state.x87_status = 0x3800;
        state.regs[0] = 0x1001;
        for op in [0x00, 0x08] {
            let insn = decode(0, &[0x0f, 0xae, op]).unwrap();
            let before = state.clone();
            assert_eq!(
                state.execute(&insn, Some(&mut mem)),
                Err(ScalarStepError::GeneralProtection)
            );
            assert_eq!(state, before);
        }
        let mut image = [0; 512];
        mem.read(0x1001, &mut image).unwrap();
        assert_eq!(image, [0; 512]);
        state.regs[0] = 0x1000;
        let restore = decode(0, &[0x48, 0x0f, 0xae, 0x08]).unwrap();
        for invalid in [0x10000u32, 0x8000_0000] {
            mem.write(0x1018, &invalid.to_le_bytes()).unwrap();
            let before = state.clone();
            assert_eq!(
                state.execute(&restore, Some(&mut mem)),
                Err(ScalarStepError::GeneralProtection)
            );
            assert_eq!(state, before);
        }
        mem.write(0x1018, &0x1fc0u32.to_le_bytes()).unwrap();
        state.execute(&restore, Some(&mut mem)).unwrap();
        assert_eq!(state.mxcsr, 0x1fc0);
    }

    #[test]
    fn packed_string_comparisons_read_all_sixteen_unaligned_bytes() {
        let mut mem = operand_page();
        mem.write(0x1001, b"a").unwrap();
        for opcode in 0x60..=0x63 {
            // PCMPESTRM/I and PCMPISTRM/I xmm0, [rdi], equal-any.
            let insn = decode(0, &[0x66, 0x0f, 0x3a, opcode, 0x07, 0]).unwrap();
            let mut state = ScalarState::new(0);
            state.regs[0] = 1;
            state.regs[2] = 1;
            state.regs[7] = 0x1001;
            state.xmm[0][0] = b'a';
            state.execute(&insn, Some(&mut mem)).unwrap();
            assert_ne!(state.rflags & 1, 0);
            state.regs[7] = 0x1ff1;
            let before = state.clone();
            assert_eq!(
                state.execute(&insn, Some(&mut mem)),
                Err(ScalarStepError::Read(MemoryError::Unmapped(0x2000)))
            );
            assert_eq!(state, before);
        }
    }

    #[test]
    fn packed_word_to_qword_extends_two_lanes_from_xmm_or_four_bytes() {
        let mut mem = operand_page();
        let input = [0, 0x80, 0xff, 0x7f];
        mem.write(0x1ffc, &input).unwrap();
        for (opcode, low) in [(0x24, (-32768i64) as u64), (0x34, 32768)] {
            for source in [0xc1, 0x00] {
                let mut state = ScalarState::new(0);
                state.regs[0] = 0x1ffc;
                state.xmm[1][..4].copy_from_slice(&input);
                let insn = decode(0, &[0x66, 0x0f, 0x38, opcode, source]).unwrap();
                state.execute(&insn, Some(&mut mem)).unwrap();
                assert_eq!(&state.xmm[0][..8], &low.to_le_bytes());
                assert_eq!(&state.xmm[0][8..], &32767u64.to_le_bytes());
            }
        }
    }

    #[test]
    fn x87_control_and_fxsave_round_trip_mxcsr_and_xmm() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: true,
        };
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        // fnstcw [rcx]; fldcw [rcx+2]; fnclex; fxsave [rdx]; fninit; fxrstor [rdx]
        mem.write(
            code,
            &[
                0xd9, 0x39, 0xd9, 0x69, 0x02, 0xdb, 0xe2, 0x0f, 0xae, 0x02, 0xdb, 0xe3, 0x0f, 0xae,
                0x0a,
            ],
        )
        .unwrap();
        let mut state = ScalarState::new(code);
        state.regs[1] = data;
        state.regs[2] = data + 16;
        state.xmm[0][0] = 0x5a;
        state.mxcsr = 0x1f80;
        state.step(&mut mem).unwrap();
        let mut stored = [0; 2];
        mem.read(data, &mut stored).unwrap();
        assert_eq!(u16::from_le_bytes(stored), 0x037f);
        mem.write(data + 2, &0x027fu16.to_le_bytes()).unwrap();
        state.step(&mut mem).unwrap();
        assert_eq!(state.x87_control, 0x027f);
        state.x87_status = 0x0001;
        state.step(&mut mem).unwrap();
        assert_eq!(state.x87_status, 0);
        state.step(&mut mem).unwrap();
        let mut image = [0; 512];
        mem.read(data + 16, &mut image).unwrap();
        assert_eq!(u16::from_le_bytes(image[0..2].try_into().unwrap()), 0x027f);
        assert_eq!(image[160], 0x5a);
        state.step(&mut mem).unwrap();
        assert_eq!(state.x87_control, 0x037f);
        state.xmm[0][0] = 0;
        state.step(&mut mem).unwrap();
        assert_eq!(state.x87_control, 0x027f);
        assert_eq!(state.xmm[0][0], 0x5a);
    }

    #[test]
    fn segment_selector_moves_zero_extend_and_keep_win64_defaults() {
        let code = 0x1_1234_0000;
        let data = 0x2_3456_0000;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(code, page, rw).unwrap();
        mem.map_zeroed(data, page, rw).unwrap();
        mem.write(
            code,
            &[
                0x8c, 0x09, // mov [rcx], cs
                0x8c, 0xc8, // mov eax, cs
                0x66, 0x8c, 0xd8, // mov ax, ds
                0x8e, 0xd8, // mov ds, ax
            ],
        )
        .unwrap();
        mem.protect(
            code,
            page,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();
        let mut state = ScalarState::new(code);
        assert_eq!(
            (state.cs, state.ds, state.es, state.fs, state.gs, state.ss),
            (0x33, 0x2b, 0x2b, 0x53, 0x2b, 0x2b)
        );
        state.regs[1] = data;
        state.regs[0] = 0xffff_ffff_ffff_ffff;
        state.step(&mut mem).unwrap();
        let mut stored = [0; 2];
        mem.read(data, &mut stored).unwrap();
        assert_eq!(u16::from_le_bytes(stored), 0x33);
        state.step(&mut mem).unwrap();
        assert_eq!(state.regs[0], 0x33);
        state.step(&mut mem).unwrap();
        assert_eq!(state.regs[0] & 0xffff, 0x2b);
        state.regs[0] = 0x53;
        state.step(&mut mem).unwrap();
        assert_eq!(state.ds, 0x53);
    }

    #[test]
    fn scalar_state_has_stable_repr_c_layout() {
        use std::mem::{align_of, offset_of};
        assert!(align_of::<ScalarState>() >= 16);
        assert_eq!(offset_of!(ScalarState, regs), 0);
        assert_eq!(offset_of!(ScalarState, rip), 128);
        assert_eq!(offset_of!(ScalarState, rflags), 136);
        assert_eq!(offset_of!(ScalarState, xmm), 144);
        assert_eq!(offset_of!(ScalarState, xmm) % 16, 0);
        assert_eq!(offset_of!(ScalarState, mxcsr), 400);
        assert_eq!(offset_of!(ScalarState, x87_control), 404);
        assert_eq!(offset_of!(ScalarState, x87_status), 406);
        assert_eq!(offset_of!(ScalarState, cs), 408);
        assert_eq!(offset_of!(ScalarState, gs_base), 424);
    }
}
