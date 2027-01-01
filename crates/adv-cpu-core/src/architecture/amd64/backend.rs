//! Long-mode execution boundary. Snapshots contain no host continuations,
//! code leases, memory mappings or run controls.
use super::{MXCSR_MASK, MemoryError, Permissions, ScalarState, memory, x87_control_word};
use crate::{ArchitecturalState, X87Register};
pub use crate::{GuestAbi, GuestVa, backend::Prot};
use std::{
    sync::{Arc, atomic::AtomicU32},
    time::Duration,
};
use thiserror::Error;

/// The first sixteen discriminants are the hardware GPR encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reg64 {
    Rax,
    Rcx,
    Rdx,
    Rbx,
    Rsp,
    Rbp,
    Rsi,
    Rdi,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
    Rip,
    Rflags,
    FsBase,
    GsBase,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("guest memory fault at {addr:?} (+{len})")]
pub struct MemFault64 {
    pub addr: GuestVa,
    pub len: u64,
}

impl MemoryError {
    pub fn address(self) -> Option<GuestVa> {
        match self {
            Self::Unmapped(at)
            | Self::AlreadyMapped(at)
            | Self::NonCanonical(at)
            | Self::PermissionDenied { address: at, .. } => Some(GuestVa(at)),
            _ => None,
        }
    }
}

impl From<Prot> for Permissions {
    fn from(prot: Prot) -> Self {
        Self {
            read: prot.contains(Prot::READ),
            write: prot.contains(Prot::WRITE),
            execute: prot.contains(Prot::EXEC),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind64 {
    Read(GuestVa),
    Write(GuestVa),
    Fetch(GuestVa),
    InvalidInstruction,
    IntegerDivideByZero,
    IntegerOverflow,
    GeneralProtection,
    AlignmentCheck,
    SimdFloatingPoint,
    X87FloatingPoint,
    Breakpoint,
    SingleStep,
    FastFail(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault64 {
    pub kind: FaultKind64,
    /// Faulting instruction, or the committed resume address for TF.
    pub rip: GuestVa,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit64 {
    /// A run stopped before the selected instruction. An explicit step
    /// executes it once, including its normal fault or host transfer.
    Probe,
    Parked,
    BudgetExceeded {
        rip: GuestVa,
        budget: Duration,
    },
    Interrupted {
        rip: GuestVa,
    },
    Reschedule,
    Syscall {
        rip: GuestVa,
        next_rip: GuestVa,
    },
    Trap {
        rip: GuestVa,
        next_rip: GuestVa,
        vector: u8,
    },
    Fault(Fault64),
}

/// Physical register order. TOP is part of the status word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X87State64 {
    pub regs: [X87Register; 8],
    pub control: u16,
    pub status: u16,
    pub tag: u16,
    pub fop: u16,
    pub fip: u64,
    pub fdp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchitecturalState64 {
    pub regs: [u64; 16],
    pub rip: GuestVa,
    pub rflags: u64,
    /// ES, CS, SS, DS, FS, GS.
    pub selectors: [u16; 6],
    pub fs_base: GuestVa,
    pub gs_base: GuestVa,
    pub x87: X87State64,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32,
    pub abi: GuestAbi,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum StateError64 {
    #[error("noncanonical guest address {0:?}")]
    NonCanonical(GuestVa),
    #[error("unsupported RFLAGS changes {0:#x}")]
    UnsupportedFlags(u64),
    #[error("unsupported x87 control changes {0:#x}")]
    UnsupportedX87Control(u16),
    #[error("reserved x87 opcode bits in {0:#x}")]
    InvalidX87Opcode(u16),
    #[error("reserved MXCSR bits in {0:#x}")]
    InvalidMxcsr(u32),
}

impl ArchitecturalState64 {
    pub fn validate_restore(&self, current: &Self) -> Result<(), StateError64> {
        for address in [self.rip, self.fs_base, self.gs_base] {
            memory::canonical(address.0).map_err(|_| StateError64::NonCanonical(address))?;
        }
        // POPFQ also permits user changes to NT and AC.
        let writable = u64::from(ArchitecturalState::WRITABLE_EFLAGS) | (1 << 14) | (1 << 18);
        let flags = (self.rflags ^ current.rflags) & !writable;
        if flags != 0 {
            return Err(StateError64::UnsupportedFlags(flags));
        }
        // Accept either representation of the fixed-one bit from a saved
        // context. Other reserved bits must be zero, independent of the owner.
        let control = self.x87.control & !(ArchitecturalState::WRITABLE_X87_CONTROL | 0x40);
        if control != 0 {
            return Err(StateError64::UnsupportedX87Control(control));
        }
        if self.x87.fop & !0x7ff != 0 {
            return Err(StateError64::InvalidX87Opcode(self.x87.fop));
        }
        if self.mxcsr & !MXCSR_MASK != 0 {
            return Err(StateError64::InvalidMxcsr(self.mxcsr));
        }
        Ok(())
    }
}

impl ScalarState {
    pub fn reg(&self, reg: Reg64) -> u64 {
        match reg {
            Reg64::Rip => self.rip,
            Reg64::Rflags => self.rflags,
            Reg64::FsBase => self.fs_base,
            Reg64::GsBase => self.gs_base,
            _ => self.regs[reg as usize],
        }
    }

    pub fn set_reg(&mut self, reg: Reg64, value: u64) {
        match reg {
            Reg64::Rip => self.rip = value,
            Reg64::Rflags => self.rflags = value,
            Reg64::FsBase => self.fs_base = value,
            Reg64::GsBase => self.gs_base = value,
            _ => self.regs[reg as usize] = value,
        }
    }

    pub fn capture_architecture(&self) -> ArchitecturalState64 {
        ArchitecturalState64 {
            regs: self.regs,
            rip: GuestVa(self.rip),
            rflags: self.rflags,
            selectors: [self.es, self.cs, self.ss, self.ds, self.fs, self.gs],
            fs_base: GuestVa(self.fs_base),
            gs_base: GuestVa(self.gs_base),
            x87: X87State64 {
                regs: self.x87_regs,
                control: x87_control_word(self.x87_control),
                status: self.x87_status,
                tag: self.x87_tag,
                fop: self.x87_fop,
                fip: self.x87_fip,
                fdp: self.x87_fdp,
            },
            xmm: self.xmm,
            mxcsr: self.mxcsr,
            abi: self.abi,
        }
    }

    pub fn restore_architecture(
        &mut self,
        state: &ArchitecturalState64,
    ) -> Result<(), StateError64> {
        state.validate_restore(&self.capture_architecture())?;
        self.regs = state.regs;
        self.rip = state.rip.0;
        self.rflags = state.rflags;
        [self.es, self.cs, self.ss, self.ds, self.fs, self.gs] = state.selectors;
        self.fs_base = state.fs_base.0;
        self.gs_base = state.gs_base.0;
        self.x87_regs = state.x87.regs;
        self.x87_control = x87_control_word(state.x87.control);
        self.x87_fop = state.x87.fop;
        self.x87_fip = state.x87.fip;
        self.x87_fdp = state.x87.fdp;
        self.x87_status = state.x87.status;
        self.x87_tag = state.x87.tag;
        self.xmm = state.xmm;
        self.mxcsr = state.mxcsr;
        self.abi = state.abi;
        Ok(())
    }
}

pub trait Guest64 {
    fn reg(&self, reg: Reg64) -> u64;
    fn set_reg(&mut self, reg: Reg64, value: u64);
    fn capture_architecture(&self) -> ArchitecturalState64;
    fn restore_architecture(&mut self, state: &ArchitecturalState64) -> Result<(), StateError64>;
    fn read(&self, addr: GuestVa, out: &mut [u8]) -> Result<(), MemFault64>;
    fn write(&mut self, addr: GuestVa, data: &[u8]) -> Result<(), MemFault64>;
    fn map(&mut self, addr: GuestVa, len: u64, prot: Prot) -> Result<(), MemFault64>;
    fn protect(&mut self, addr: GuestVa, len: u64, prot: Prot) -> Result<(), MemFault64>;
    fn unmap(&mut self, addr: GuestVa, len: u64) -> Result<(), MemFault64>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrapAction64 {
    Continue,
    Park,
}

pub trait TrapHandler64 {
    /// Receives only Trap or Syscall, with RIP already advanced to next_rip.
    fn on_trap(&mut self, guest: &mut dyn Guest64, exit: Exit64) -> TrapAction64;
}

pub trait Backend64: Guest64 {
    fn set_execution_budget(&mut self, budget: Option<Duration>);
    fn execution_budget(&self) -> Option<Duration>;
    fn set_host_interrupt_flag(&mut self, interrupt: Arc<AtomicU32>);
    fn set_host_interrupts(&mut self, enabled: bool);
    fn host_interrupt_pending(&self) -> bool;
    /// The linear address of the last fault, including alignment and MXCSR operands.
    fn fault_address(&self) -> Option<GuestVa>;
    /// Without a handler, return at each syscall and software interrupt.
    fn run(&mut self, handler: Option<&mut dyn TrapHandler64>) -> Exit64;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_restore_never_partially_switches_threads() {
        let mut live = ScalarState::new(0x1_0000_2000);
        let original = live.clone();
        let mut next = live.capture_architecture();
        next.abi = GuestAbi::SysV64;
        next.regs[15] = u64::MAX;
        next.rip = GuestVa(0x2_0000_4000);
        next.gs_base = GuestVa(0x3_0000_8000);
        next.xmm[15] = [0x5a; 16];
        next.x87.regs[7] = X87Register([0x93; 10]);
        next.x87.fop = 0x7ff;
        next.x87.fip = 0x3_0000_0001;
        next.x87.fdp = 0x4_0000_0002;
        for edit in [
            (|s: &mut ArchitecturalState64| s.mxcsr |= 1 << 16) as fn(&mut ArchitecturalState64),
            |s| s.x87.control ^= 1 << 15,
            |s| s.x87.fop |= 1 << 11,
            |s| s.rflags |= 1 << 63,
            |s| s.fs_base = GuestVa(1 << 47),
            |s| s.rip = GuestVa(1 << 47),
        ] {
            let mut invalid = next.clone();
            edit(&mut invalid);
            assert!(live.restore_architecture(&invalid).is_err());
            assert_eq!(live, original);
        }
        live.restore_architecture(&next).unwrap();
        assert_eq!(live.capture_architecture(), next);
    }
}
