//! Shared AArch64 execution ABI, runtime state, trampolines and C slow-path
//! helpers for continuous AMD64 block execution (both Tier-1 and Tier-2 SSA).

use crate::asm::Asm;
use crate::encode::{self, Index, Reg, Size, VReg, VSize};
use adv_cpu_core::amd64::{Access, GuestAddressSpace, MemoryError, PAGE_SIZE, ScalarState};
use std::mem::offset_of;

pub const TLB_ENTRIES: usize = 1024;
pub const TLB_MASK: u32 = (TLB_ENTRIES as u32) - 1;
pub const INDIRECT_ENTRIES: usize = 65536;
pub const INDIRECT_MASK: u32 = (INDIRECT_ENTRIES as u32) - 1;

/// Invalid guest-page tag (unaligned, so no real 4 KiB page can match).
pub const INVALID_TLB_PAGE: u64 = 1;

/// Resident register assignments across Tier-1 and Tier-2 AMD64 native code.
/// `x18` is strictly untouched (reserved platform register on macOS/Windows).
pub const RT_REG: Reg = Reg::new(29);
pub const STATE_REG: Reg = Reg::new(28);
pub const COUNTDOWN_REG: Reg = Reg::new(27);
pub const RFLAGS_REG: Reg = Reg::new(14);
pub const SCRATCH: Reg = Reg::new(15);
pub const ADDR_REG: Reg = Reg::new(16);
pub const VAL_REG: Reg = Reg::new(17);
pub const SP: Reg = Reg::new(31);

/// Maps AMD64 GPR index `0..=15` (`RAX..=R15`) to its hardware-resident AArch64 register.
/// `RAX..=RDI` occupy callee-saved `x19..=x26`; `R8..=R15` occupy `x6..=x13`.
pub const fn gpr_reg(index: u8) -> Reg {
    match index {
        0 => Reg::new(19), // RAX
        1 => Reg::new(20), // RCX
        2 => Reg::new(21), // RDX
        3 => Reg::new(22), // RBX
        4 => Reg::new(23), // RSP
        5 => Reg::new(24), // RBP
        6 => Reg::new(25), // RSI
        7 => Reg::new(26), // RDI
        8 => Reg::new(6),  // R8
        9 => Reg::new(7),  // R9
        10 => Reg::new(8), // R10
        11 => Reg::new(9), // R11
        12 => Reg::new(10),
        13 => Reg::new(11),
        14 => Reg::new(12),
        15 => Reg::new(13),
        _ => panic!("invalid AMD64 GPR index"),
    }
}

/// Maps AMD64 XMM index `0..=15` to `v0..=v15`. `v16..=v31` remain scratch.
pub const fn xmm_reg(index: u8) -> VReg {
    assert!(index < 16);
    VReg::new(index)
}

/// `ScalarState` field offsets verified by unit tests in `adv-cpu-core`.
pub const STATE_OFF_REGS: u32 = offset_of!(ScalarState, regs) as u32;
pub const STATE_OFF_RIP: u32 = offset_of!(ScalarState, rip) as u32;
pub const STATE_OFF_RFLAGS: u32 = offset_of!(ScalarState, rflags) as u32;
pub const STATE_OFF_XMM: u32 = offset_of!(ScalarState, xmm) as u32;
pub const STATE_OFF_MXCSR: u32 = offset_of!(ScalarState, mxcsr) as u32;
pub const STATE_OFF_GS_BASE: u32 = offset_of!(ScalarState, gs_base) as u32;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Amd64Exit {
    Budget = 0,
    Fallthrough = 1,
    RootReturn = 2,
    StackGrowth = 3,
    ThunkEntry = 4,
    Fallback = 5,
    Fault = 6,
    IndirectMiss = 7,
    LinkMiss = 8,
    DivideError = 9,
    MxcsrFallback = 10,
    SelfModifyingCode = 12,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Amd64FaultKind {
    None = 0,
    ReadUnmapped = 1,
    ReadPermission = 2,
    WriteUnmapped = 3,
    WritePermission = 4,
    NonCanonical = 5,
    AddressOverflow = 6,
    MisalignedSimd = 7,
    ZeroGsBase = 8,
    WriteNonCanonical = 9,
    WriteAddressOverflow = 10,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TlbEntry {
    pub guest_page: u64,
    pub host_page: usize,
}

impl Default for TlbEntry {
    fn default() -> Self {
        Self {
            guest_page: INVALID_TLB_PAGE,
            host_page: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IndirectEntry {
    pub guest_rip: u64,
    pub host_target: usize,
}

pub type MemReadSlowFn = extern "C" fn(*mut Amd64Runtime, u64, u64, *mut u64) -> u64;
pub type MemWriteSlowFn = extern "C" fn(*mut Amd64Runtime, u64, u64, *const u64) -> u64;
pub type RdtscHelperFn = extern "C" fn(*mut Amd64Runtime) -> u64;
pub type CpuidHelperFn = extern "C" fn(*mut Amd64Runtime, u32, u32, *mut u32);
pub type DivHelperFn = extern "C" fn(*mut Amd64Runtime, u64, u64, u64, u64, u64, *mut u64) -> u64;

#[repr(C)]
pub struct StringRegs {
    pub rax: u64,
    pub rcx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rflags: u64,
    pub max_iters: u64,
    pub completed: u64,
}

pub type StringHelperFn = extern "C" fn(*mut Amd64Runtime, u64, *mut StringRegs) -> u64;
pub type MaskMovHelperFn = extern "C" fn(*mut Amd64Runtime, u64, *const u8, *const u8) -> u64;
pub type KernelHelperFn = extern "C" fn(*mut Amd64Runtime, u32, i64) -> i64;

#[repr(C, align(64))]
pub struct Amd64Runtime {
    pub state: *mut ScalarState,
    pub memory: *mut GuestAddressSpace,

    pub exit_reason: u32,
    pub exit_inst_idx: u32,
    pub exit_block_id: u32,
    pub fault_kind: u32,
    pub exit_rip: u64,
    pub fault_addr: u64,
    pub prev_rsp: u64,

    pub root_rsp: u64,
    pub stack_committed_low: u64,
    pub stack_end: u64,
    pub thunk_start: u64,
    pub thunk_end: u64,

    pub pure_native_insts: u64,
    pub checked_reads: u64,
    pub checked_writes: u64,
    pub executed_blocks: u64,
    pub block_link_hits: u64,
    pub self_loop_iterations: u64,
    pub memory_slow_paths: u64,
    pub kernel_iterations: u64,

    pub exit_trampoline: usize,
    pub mem_read_trampoline: usize,
    pub mem_write_trampoline: usize,
    pub kernel_trampoline: usize,
    pub mem_read_slow: MemReadSlowFn,
    pub mem_write_slow: MemWriteSlowFn,
    pub rdtsc_helper: RdtscHelperFn,
    pub cpuid_helper: CpuidHelperFn,
    pub div_helper: DivHelperFn,
    pub string_helper: StringHelperFn,
    pub maskmov_helper: MaskMovHelperFn,
    pub kernel_helper: KernelHelperFn,
    pub kernel_ctx: *const u8,
    pub kernel_ctx_len: usize,

    /// Last memory/code generations observed by the TLBs.
    pub observed_space_id: u64,
    pub observed_mapping_gen: u64,
    pub observed_code_gen: u64,

    // Keep limit and permissions adjacent for one LDP in generated code.
    pub window_limit: u64,
    pub window_flags: usize,
    pub window_base: usize,
    /// Engine-owned counters indexed by block ID, refreshed before native entry.
    pub profile_entries: *mut u64,
    pub indirect_table: *mut IndirectEntry,
    pub read_tlb: [TlbEntry; TLB_ENTRIES],
    pub write_tlb: [TlbEntry; TLB_ENTRIES],
}

pub const RT_OFF_STATE: u32 = offset_of!(Amd64Runtime, state) as u32;
pub const RT_OFF_EXIT_REASON: u32 = offset_of!(Amd64Runtime, exit_reason) as u32;
pub const RT_OFF_EXIT_INST_IDX: u32 = offset_of!(Amd64Runtime, exit_inst_idx) as u32;
pub const RT_OFF_EXIT_BLOCK_ID: u32 = offset_of!(Amd64Runtime, exit_block_id) as u32;
pub const RT_OFF_FAULT_KIND: u32 = offset_of!(Amd64Runtime, fault_kind) as u32;
pub const RT_OFF_EXIT_RIP: u32 = offset_of!(Amd64Runtime, exit_rip) as u32;
pub const RT_OFF_FAULT_ADDR: u32 = offset_of!(Amd64Runtime, fault_addr) as u32;
pub const RT_OFF_PREV_RSP: u32 = offset_of!(Amd64Runtime, prev_rsp) as u32;
pub const RT_OFF_ROOT_RSP: u32 = offset_of!(Amd64Runtime, root_rsp) as u32;
pub const RT_OFF_STACK_COMMITTED_LOW: u32 = offset_of!(Amd64Runtime, stack_committed_low) as u32;
pub const RT_OFF_PURE_NATIVE: u32 = offset_of!(Amd64Runtime, pure_native_insts) as u32;
pub const RT_OFF_CHECKED_READS: u32 = offset_of!(Amd64Runtime, checked_reads) as u32;
pub const RT_OFF_CHECKED_WRITES: u32 = offset_of!(Amd64Runtime, checked_writes) as u32;
pub const RT_OFF_EXECUTED_BLOCKS: u32 = offset_of!(Amd64Runtime, executed_blocks) as u32;
pub const RT_OFF_BLOCK_LINK_HITS: u32 = offset_of!(Amd64Runtime, block_link_hits) as u32;
pub const RT_OFF_SELF_LOOP_ITERS: u32 = offset_of!(Amd64Runtime, self_loop_iterations) as u32;
pub const RT_OFF_EXIT_TRAMPOLINE: u32 = offset_of!(Amd64Runtime, exit_trampoline) as u32;
pub const RT_OFF_MEM_READ_TRAMPOLINE: u32 = offset_of!(Amd64Runtime, mem_read_trampoline) as u32;
pub const RT_OFF_MEM_WRITE_TRAMPOLINE: u32 = offset_of!(Amd64Runtime, mem_write_trampoline) as u32;
pub const RT_OFF_KERNEL_TRAMPOLINE: u32 = offset_of!(Amd64Runtime, kernel_trampoline) as u32;
pub const RT_OFF_MEM_READ_SLOW: u32 = offset_of!(Amd64Runtime, mem_read_slow) as u32;
pub const RT_OFF_MEM_WRITE_SLOW: u32 = offset_of!(Amd64Runtime, mem_write_slow) as u32;
pub const RT_OFF_RDTSC_HELPER: u32 = offset_of!(Amd64Runtime, rdtsc_helper) as u32;
pub const RT_OFF_CPUID_HELPER: u32 = offset_of!(Amd64Runtime, cpuid_helper) as u32;
pub const RT_OFF_DIV_HELPER: u32 = offset_of!(Amd64Runtime, div_helper) as u32;
pub const RT_OFF_STRING_HELPER: u32 = offset_of!(Amd64Runtime, string_helper) as u32;
pub const RT_OFF_MASKMOV_HELPER: u32 = offset_of!(Amd64Runtime, maskmov_helper) as u32;
pub const RT_OFF_KERNEL_HELPER: u32 = offset_of!(Amd64Runtime, kernel_helper) as u32;
pub const RT_OFF_WINDOW_LIMIT: u32 = offset_of!(Amd64Runtime, window_limit) as u32;
pub const RT_OFF_WINDOW_BASE: u32 = offset_of!(Amd64Runtime, window_base) as u32;
const _: () = assert!(offset_of!(Amd64Runtime, window_flags) == RT_OFF_WINDOW_LIMIT as usize + 8);
pub const RT_OFF_READ_TLB: u32 = offset_of!(Amd64Runtime, read_tlb) as u32;
pub const RT_OFF_WRITE_TLB: u32 = offset_of!(Amd64Runtime, write_tlb) as u32;
pub const RT_OFF_INDIRECT_TABLE: u32 = offset_of!(Amd64Runtime, indirect_table) as u32;

/// Count budget-admitted block visits, including linked entries and backedges.
/// x0 and x1 are scratch in both tiers. Preserve NZCV and the loop counter.
pub(crate) fn emit_profile_visit(a: &mut Asm, block_id: u32) {
    let ptr = Reg::new(0);
    let value = Reg::new(1);
    a.emit(encode::ldr(
        Size::X,
        ptr,
        RT_REG,
        offset_of!(Amd64Runtime, profile_entries) as u32,
    ));
    a.record_id_site();
    emit_mov_imm64(a, value, u64::from(block_id));
    a.emit(encode::add(Size::X, ptr, ptr, value, encode::Shift::Lsl, 3));
    a.emit(encode::ldr(Size::X, value, ptr, 0));
    a.emit(encode::add_imm(Size::X, value, value, 1, false));
    a.emit(encode::str(Size::X, value, ptr, 0));
}

/// Add `count_reg << shift` visits to `profile_entries[block_id]`.
/// Clobbers `x0` and `x1`.
pub(crate) fn emit_profile_visit_scaled(a: &mut Asm, block_id: u32, count_reg: Reg, shift: u32) {
    let ptr = Reg::new(0);
    let value = Reg::new(1);
    a.emit(encode::ldr(
        Size::X,
        ptr,
        RT_REG,
        offset_of!(Amd64Runtime, profile_entries) as u32,
    ));
    a.record_id_site();
    emit_mov_imm64(a, value, u64::from(block_id));
    a.emit(encode::add(Size::X, ptr, ptr, value, encode::Shift::Lsl, 3));
    a.emit(encode::ldr(Size::X, value, ptr, 0));
    a.emit(encode::add(
        Size::X,
        value,
        value,
        count_reg,
        encode::Shift::Lsl,
        shift,
    ));
    a.emit(encode::str(Size::X, value, ptr, 0));
}

impl Default for Amd64Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Amd64Runtime {
    pub fn new() -> Self {
        Self {
            state: std::ptr::null_mut(),
            memory: std::ptr::null_mut(),
            exit_reason: 0,
            exit_inst_idx: 0,
            exit_block_id: 0,
            fault_kind: 0,
            exit_rip: 0,
            fault_addr: 0,
            prev_rsp: 0,
            root_rsp: u64::MAX,
            stack_committed_low: 0,
            stack_end: 0,
            thunk_start: u64::MAX,
            thunk_end: u64::MAX,
            pure_native_insts: 0,
            checked_reads: 0,
            checked_writes: 0,
            executed_blocks: 0,
            block_link_hits: 0,
            self_loop_iterations: 0,
            memory_slow_paths: 0,
            kernel_iterations: 0,
            exit_trampoline: 0,
            mem_read_trampoline: 0,
            mem_write_trampoline: 0,
            kernel_trampoline: 0,
            mem_read_slow: default_mem_read_slow,
            mem_write_slow: default_mem_write_slow,
            rdtsc_helper: default_rdtsc_helper,
            cpuid_helper: default_cpuid_helper,
            div_helper: default_div_helper,
            string_helper: default_string_helper,
            maskmov_helper: default_maskmov_helper,
            kernel_helper: default_kernel_helper,
            kernel_ctx: std::ptr::null(),
            kernel_ctx_len: 0,
            observed_space_id: 0,
            observed_mapping_gen: 0,
            observed_code_gen: 0,
            window_limit: 0,
            window_flags: 0,
            window_base: 0,
            profile_entries: std::ptr::null_mut(),
            indirect_table: Box::into_raw(
                vec![IndirectEntry::default(); INDIRECT_ENTRIES].into_boxed_slice(),
            ) as *mut IndirectEntry,
            read_tlb: [TlbEntry::default(); TLB_ENTRIES],
            write_tlb: [TlbEntry::default(); TLB_ENTRIES],
        }
    }

    pub fn flush_tlbs(&mut self) {
        self.read_tlb.fill(TlbEntry::default());
        self.write_tlb.fill(TlbEntry::default());
    }

    pub fn flush_indirect(&mut self) {
        if !self.indirect_table.is_null() {
            // SAFETY: `indirect_table` holds `INDIRECT_ENTRIES` elements allocated in `new()`.
            let entries =
                unsafe { std::slice::from_raw_parts_mut(self.indirect_table, INDIRECT_ENTRIES) };
            entries.fill(IndirectEntry::default());
        }
    }

    pub fn reset_counters(&mut self) {
        self.pure_native_insts = 0;
        self.checked_reads = 0;
        self.checked_writes = 0;
        self.executed_blocks = 0;
        self.block_link_hits = 0;
        self.self_loop_iterations = 0;
        self.memory_slow_paths = 0;
        self.kernel_iterations = 0;
    }

    pub(crate) fn indirect_slot(&mut self, guest_rip: u64) -> Option<&mut IndirectEntry> {
        if self.indirect_table.is_null() {
            return None;
        }
        let idx = ((guest_rip ^ (guest_rip >> 16)) as usize) & INDIRECT_MASK as usize;
        // SAFETY: the mask bounds the index and native execution is stopped
        // while the owner holds the exclusive runtime reference.
        Some(unsafe { &mut *self.indirect_table.add(idx) })
    }

    pub fn record_indirect(&mut self, guest_rip: u64, host_target: usize) {
        if let Some(slot) = self.indirect_slot(guest_rip) {
            *slot = IndirectEntry {
                guest_rip,
                host_target,
            };
        }
    }

    pub(crate) fn forget_indirect(&mut self, guest_rip: u64) {
        if let Some(slot) = self.indirect_slot(guest_rip)
            && slot.guest_rip == guest_rip
        {
            *slot = IndirectEntry::default();
        }
    }

    pub fn sync_memory_generations(&mut self, memory: &GuestAddressSpace) {
        (self.window_limit, self.window_flags, self.window_base) = memory.native_window();
        let id = memory.id();
        if self.observed_space_id != id {
            self.flush_indirect();
        }
        let mg = memory.mapping_generation();
        let cg = memory.code_generation();
        if self.observed_space_id != id
            || self.observed_mapping_gen != mg
            || self.observed_code_gen != cg
        {
            self.flush_tlbs();
            self.observed_space_id = id;
            self.observed_mapping_gen = mg;
            self.observed_code_gen = cg;
        }
    }
}

impl Drop for Amd64Runtime {
    fn drop(&mut self) {
        if !self.indirect_table.is_null() {
            // SAFETY: `indirect_table` was allocated via `Box::into_raw` with `INDIRECT_ENTRIES` elements.
            unsafe {
                let _ = Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    self.indirect_table,
                    INDIRECT_ENTRIES,
                ));
            }
            self.indirect_table = std::ptr::null_mut();
        }
    }
}

fn record_memory_error(rt: &mut Amd64Runtime, err: MemoryError, access: Access) {
    let (kind, addr) = match err {
        MemoryError::Unmapped(a) => (
            if access == Access::Write {
                Amd64FaultKind::WriteUnmapped
            } else {
                Amd64FaultKind::ReadUnmapped
            },
            a,
        ),
        MemoryError::PermissionDenied { address, access: a } => (
            if a == Access::Write {
                Amd64FaultKind::WritePermission
            } else {
                Amd64FaultKind::ReadPermission
            },
            address,
        ),
        MemoryError::NonCanonical(a) => (
            if access == Access::Write {
                Amd64FaultKind::WriteNonCanonical
            } else {
                Amd64FaultKind::NonCanonical
            },
            a,
        ),
        MemoryError::AddressOverflow
        | MemoryError::InvalidPageRange
        | MemoryError::PageLimit
        | MemoryError::AlreadyMapped(_) => (
            if access == Access::Write {
                Amd64FaultKind::WriteAddressOverflow
            } else {
                Amd64FaultKind::AddressOverflow
            },
            0,
        ),
    };
    rt.fault_kind = kind as u32;
    rt.fault_addr = addr;
}

pub extern "C" fn default_mem_read_slow(
    rt: *mut Amd64Runtime,
    addr: u64,
    width: u64,
    out_ptr: *mut u64,
) -> u64 {
    // SAFETY: runtime owns live state/memory pointers for the duration of the native call.
    let rt = unsafe { &mut *rt };
    rt.memory_slow_paths += 1;
    let memory = unsafe { &*rt.memory };
    let mut buf = [0u8; 16];
    let len = width as usize;
    if let Err(err) = memory.read(addr, &mut buf[..len]) {
        record_memory_error(rt, err, Access::Read);
        return 1;
    }
    let lo = u64::from_le_bytes(buf[..8].try_into().unwrap());
    let hi = u64::from_le_bytes(buf[8..16].try_into().unwrap());
    unsafe {
        *out_ptr = lo;
        if len > 8 {
            *out_ptr.add(1) = hi;
        }
    }
    let page = addr & !(PAGE_SIZE as u64 - 1);
    if ((addr & (PAGE_SIZE as u64 - 1)) as usize) + len <= PAGE_SIZE
        && let Some(host_page) = memory.translate_fast(page, false)
    {
        let idx = ((page >> 12) as usize) & TLB_MASK as usize;
        rt.read_tlb[idx] = TlbEntry {
            guest_page: page,
            host_page: host_page as usize,
        };
    }
    0
}

pub extern "C" fn default_mem_write_slow(
    rt: *mut Amd64Runtime,
    addr: u64,
    width: u64,
    val_ptr: *const u64,
) -> u64 {
    // SAFETY: runtime owns live state/memory pointers for the duration of the native call.
    let rt = unsafe { &mut *rt };
    rt.memory_slow_paths += 1;
    let memory = unsafe { &mut *rt.memory };
    let len = width as usize;
    let mut buf = [0u8; 16];
    unsafe {
        buf[..8].copy_from_slice(&(*val_ptr).to_le_bytes());
        if len > 8 {
            buf[8..16].copy_from_slice(&(*val_ptr.add(1)).to_le_bytes());
        }
    }
    let cg_before = memory.code_generation();
    if let Err(err) = memory.write(addr, &buf[..len]) {
        record_memory_error(rt, err, Access::Write);
        return 1;
    }
    let page = addr & !(PAGE_SIZE as u64 - 1);
    if ((addr & (PAGE_SIZE as u64 - 1)) as usize) + len <= PAGE_SIZE
        && let Some(host_page) = memory.translate_fast(page, true)
    {
        let idx = ((page >> 12) as usize) & TLB_MASK as usize;
        rt.write_tlb[idx] = TlbEntry {
            guest_page: page,
            host_page: host_page as usize,
        };
    }
    if memory.code_generation() != cg_before {
        2
    } else {
        0
    }
}

pub extern "C" fn default_maskmov_helper(
    rt: *mut Amd64Runtime,
    addr: u64,
    data_ptr: *const u8,
    mask_ptr: *const u8,
) -> u64 {
    // SAFETY: runtime owns live state/memory pointers and caller passes 16-byte stack buffers.
    let rt = unsafe { &mut *rt };
    rt.memory_slow_paths += 1;
    let memory = unsafe { &mut *rt.memory };
    let (data, mask) = unsafe {
        (
            std::slice::from_raw_parts(data_ptr, 16),
            std::slice::from_raw_parts(mask_ptr, 16),
        )
    };
    let cg_before = memory.code_generation();
    // Check only selected bytes before committing any write (matching x86 MASKMOVDQU).
    for (i, &m) in mask.iter().enumerate() {
        if m & 0x80 != 0
            && let Err(err) = memory.check(addr.wrapping_add(i as u64), 1, Access::Write)
        {
            record_memory_error(rt, err, Access::Write);
            return 1;
        }
    }
    for (i, (&m, &b)) in mask.iter().zip(data.iter()).enumerate() {
        if m & 0x80 != 0
            && let Err(err) = memory.write(addr.wrapping_add(i as u64), &[b])
        {
            record_memory_error(rt, err, Access::Write);
            return 1;
        }
    }
    let page = addr & !(PAGE_SIZE as u64 - 1);
    if ((addr & (PAGE_SIZE as u64 - 1)) as usize) + 16 <= PAGE_SIZE
        && let Some(host_page) = memory.translate_fast(page, true)
    {
        let idx = ((page >> 12) as usize) & TLB_MASK as usize;
        rt.write_tlb[idx] = TlbEntry {
            guest_page: page,
            host_page: host_page as usize,
        };
    }
    if memory.code_generation() != cg_before {
        2
    } else {
        0
    }
}

pub extern "C" fn default_rdtsc_helper(rt: *mut Amd64Runtime) -> u64 {
    let rt = unsafe { &mut *rt };
    let state = unsafe { &mut *rt.state };
    state.tsc.read(None)
}

pub extern "C" fn default_cpuid_helper(
    _rt: *mut Amd64Runtime,
    leaf: u32,
    subleaf: u32,
    out_regs: *mut u32,
) {
    let vals = adv_cpu_core::cpu_profile::cpuid_amd64(leaf, subleaf);
    unsafe {
        for (i, v) in vals.into_iter().enumerate() {
            *out_regs.add(i) = v;
        }
    }
}

pub extern "C" fn default_div_helper(
    _rt: *mut Amd64Runtime,
    width: u64,
    signed: u64,
    lo: u64,
    hi: u64,
    divisor: u64,
    out_q_r: *mut u64,
) -> u64 {
    let (q, r) = if signed != 0 {
        match width {
            1 => {
                let d = divisor as i8 as i16;
                if d == 0 {
                    return 1;
                }
                let n = lo as u16 as i16;
                let Some(q) = n.checked_div(d) else { return 1 };
                if q < i8::MIN as i16 || q > i8::MAX as i16 {
                    return 1;
                }
                ((q as i8 as u8) as u64, ((n % d) as i8 as u8) as u64)
            }
            2 => {
                let d = divisor as i16 as i32;
                if d == 0 {
                    return 1;
                }
                let n = (((hi as u16 as u32) << 16) | (lo as u16 as u32)) as i32;
                let Some(q) = n.checked_div(d) else { return 1 };
                if q < i16::MIN as i32 || q > i16::MAX as i32 {
                    return 1;
                }
                ((q as i16 as u16) as u64, ((n % d) as i16 as u16) as u64)
            }
            4 => {
                let d = divisor as i32 as i64;
                if d == 0 {
                    return 1;
                }
                let n = (((hi as u32 as u64) << 32) | (lo as u32 as u64)) as i64;
                let Some(q) = n.checked_div(d) else { return 1 };
                if q < i32::MIN as i64 || q > i32::MAX as i64 {
                    return 1;
                }
                ((q as i32 as u32) as u64, ((n % d) as i32 as u32) as u64)
            }
            8 => {
                let d = divisor as i64 as i128;
                if d == 0 {
                    return 1;
                }
                let n = (((hi as u128) << 64) | lo as u128) as i128;
                let Some(q) = n.checked_div(d) else { return 1 };
                if q < i64::MIN as i128 || q > i64::MAX as i128 {
                    return 1;
                }
                ((q as i64) as u64, ((n % d) as i64) as u64)
            }
            _ => return 1,
        }
    } else {
        match width {
            1 => {
                let d = divisor as u8 as u16;
                if d == 0 {
                    return 1;
                }
                let n = lo as u16;
                let q = n / d;
                if q > u8::MAX as u16 {
                    return 1;
                }
                (q as u64, (n % d) as u64)
            }
            2 => {
                let d = divisor as u16 as u32;
                if d == 0 {
                    return 1;
                }
                let n = ((hi as u16 as u32) << 16) | (lo as u16 as u32);
                let q = n / d;
                if q > u16::MAX as u32 {
                    return 1;
                }
                (q as u64, (n % d) as u64)
            }
            4 => {
                let d = divisor as u32 as u64;
                if d == 0 {
                    return 1;
                }
                let n = ((hi as u32 as u64) << 32) | (lo as u32 as u64);
                let q = n / d;
                if q > u32::MAX as u64 {
                    return 1;
                }
                (q, n % d)
            }
            8 => {
                let d = divisor as u128;
                if d == 0 {
                    return 1;
                }
                let n = ((hi as u128) << 64) | lo as u128;
                let q = n / d;
                if q > u64::MAX as u128 {
                    return 1;
                }
                (q as u64, (n % d) as u64)
            }
            _ => return 1,
        }
    };
    unsafe {
        *out_q_r = q;
        *out_q_r.add(1) = r;
    }
    0
}

/// Checked page-chunked string fill/copy helper for `STOS*` and `MOVS*` (including `REP`).
/// `op_code`: bits 0..4 = kind (0 = Stos, 1 = Movs), bits 4..8 = width (1/2/4/8),
/// bit 8 = repeated.
/// Returns: 0 = done, 1 = budget exhausted (`rcx > 0`), 2 = fault, 3 = SMC.
pub extern "C" fn default_string_helper(
    rt: *mut Amd64Runtime,
    op_code: u64,
    regs_ptr: *mut StringRegs,
) -> u64 {
    let rt = unsafe { &mut *rt };
    let memory = unsafe { &mut *rt.memory };
    let regs = unsafe { &mut *regs_ptr };
    let kind = op_code & 0xf;
    let width = ((op_code >> 4) & 0xf) as usize;
    let repeated = (op_code & 0x100) != 0;

    if repeated && regs.rcx == 0 {
        rt.pure_native_insts += 1;
        regs.completed = 0;
        return 0;
    }

    let limit = if repeated {
        regs.rcx.min(regs.max_iters)
    } else {
        1
    };
    let df = (regs.rflags & (1 << 10)) != 0;
    let step_bytes = width as u64;
    let delta = if df {
        step_bytes.wrapping_neg()
    } else {
        step_bytes
    };
    let val_bytes = regs.rax.to_le_bytes();
    let mut rsi = regs.rsi;
    let mut rdi = regs.rdi;
    let mut done = 0u64;
    let mut remaining = limit;
    let mut status = 0u64;

    while remaining > 0 {
        if kind == 0 {
            // STOS
            if !df {
                let page = rdi & !(PAGE_SIZE as u64 - 1);
                let off = (rdi & (PAGE_SIZE as u64 - 1)) as usize;
                if off + width <= PAGE_SIZE
                    && let Some(host_page) = memory.translate_fast(page, true)
                {
                    let avail = ((PAGE_SIZE - off) / width) as u64;
                    let chunk = remaining.min(avail) as usize;
                    let dst = unsafe {
                        std::slice::from_raw_parts_mut(host_page.add(off), chunk * width)
                    };
                    match width {
                        1 => dst.fill(val_bytes[0]),
                        2 => {
                            let pat: [u8; 2] = [val_bytes[0], val_bytes[1]];
                            for slot in dst.as_chunks_mut::<2>().0 {
                                *slot = pat;
                            }
                        }
                        4 => {
                            let pat: [u8; 4] = val_bytes[..4].try_into().unwrap();
                            for slot in dst.as_chunks_mut::<4>().0 {
                                *slot = pat;
                            }
                        }
                        8 => {
                            for slot in dst.as_chunks_mut::<8>().0 {
                                *slot = val_bytes;
                            }
                        }
                        _ => unreachable!(),
                    }
                    rdi = rdi.wrapping_add((chunk * width) as u64);
                    done += chunk as u64;
                    remaining -= chunk as u64;
                    continue;
                }
            }
            let cg_before = memory.code_generation();
            if let Err(err) = memory.write(rdi, &val_bytes[..width]) {
                record_memory_error(rt, err, Access::Write);
                status = 2;
                break;
            }
            rdi = rdi.wrapping_add(delta);
            done += 1;
            remaining -= 1;
            if memory.code_generation() != cg_before {
                status = 3;
                break;
            }
        } else {
            // MOVS
            if !df {
                let src_page = rsi & !(PAGE_SIZE as u64 - 1);
                let dst_page = rdi & !(PAGE_SIZE as u64 - 1);
                let src_off = (rsi & (PAGE_SIZE as u64 - 1)) as usize;
                let dst_off = (rdi & (PAGE_SIZE as u64 - 1)) as usize;
                if src_off + width <= PAGE_SIZE
                    && dst_off + width <= PAGE_SIZE
                    && let (Some(src_ptr), Some(dst_ptr)) = (
                        memory.translate_fast(src_page, false),
                        memory.translate_fast(dst_page, true),
                    )
                {
                    let avail = ((PAGE_SIZE - src_off) / width).min((PAGE_SIZE - dst_off) / width);
                    let chunk = remaining.min(avail as u64) as usize;
                    let bytes = chunk * width;
                    unsafe {
                        if src_page != dst_page {
                            std::ptr::copy_nonoverlapping(
                                src_ptr.add(src_off),
                                dst_ptr.add(dst_off),
                                bytes,
                            );
                        } else if dst_off <= src_off || dst_off >= src_off + bytes {
                            std::ptr::copy(src_ptr.add(src_off), dst_ptr.add(dst_off), bytes);
                        } else {
                            // Forward overlapping copy on the same page repeats the prefix element-by-element.
                            for k in 0..chunk {
                                let d = k * width;
                                std::ptr::copy(
                                    src_ptr.add(src_off + d),
                                    dst_ptr.add(dst_off + d),
                                    width,
                                );
                            }
                        }
                    }
                    rsi = rsi.wrapping_add(bytes as u64);
                    rdi = rdi.wrapping_add(bytes as u64);
                    done += chunk as u64;
                    remaining -= chunk as u64;
                    continue;
                }
            }
            let mut buf = [0u8; 8];
            if let Err(err) = memory.read(rsi, &mut buf[..width]) {
                record_memory_error(rt, err, Access::Read);
                status = 2;
                break;
            }
            let cg_before = memory.code_generation();
            if let Err(err) = memory.write(rdi, &buf[..width]) {
                record_memory_error(rt, err, Access::Write);
                status = 2;
                break;
            }
            rsi = rsi.wrapping_add(delta);
            rdi = rdi.wrapping_add(delta);
            done += 1;
            remaining -= 1;
            if memory.code_generation() != cg_before {
                status = 3;
                break;
            }
        }
    }

    regs.rsi = rsi;
    regs.rdi = rdi;
    if repeated {
        regs.rcx = regs.rcx.wrapping_sub(done);
    }
    regs.completed = done;
    rt.checked_writes += done;
    if kind == 1 {
        rt.checked_reads += done;
    }
    if status == 0 && repeated && regs.rcx != 0 {
        1
    } else {
        status
    }
}

/// Emit `mov` of an arbitrary 64-bit constant into `rd` using minimal `movz`/`movk`.
pub fn emit_mov_imm64(a: &mut Asm, rd: Reg, value: u64) {
    if value == 0 {
        a.emit(encode::movz(Size::X, rd, 0, 0));
        return;
    }
    let mut emitted = false;
    for shift in (0..64).step_by(16) {
        let part = ((value >> shift) & 0xffff) as u16;
        if part != 0 {
            if !emitted {
                a.emit(encode::movz(Size::X, rd, part, shift));
                emitted = true;
            } else {
                a.emit(encode::movk(Size::X, rd, part, shift));
            }
        }
    }
}

/// Emit `add rd, rn, #offset` for arbitrary unsigned byte offsets (uses `SCRATCH` if large).
pub fn emit_add_u32(a: &mut Asm, rd: Reg, rn: Reg, offset: u32) {
    if offset == 0 {
        if rd != rn {
            a.emit(encode::mov(Size::X, rd, rn));
        }
        return;
    }
    if offset < (1 << 12) {
        a.emit(encode::add_imm(Size::X, rd, rn, offset, false));
    } else if (offset & 0xfff) == 0 && (offset >> 12) < (1 << 12) {
        a.emit(encode::add_imm(Size::X, rd, rn, offset >> 12, true));
    } else if offset < (1 << 24) {
        a.emit(encode::add_imm(Size::X, rd, rn, offset >> 12, true));
        a.emit(encode::add_imm(Size::X, rd, rd, offset & 0xfff, false));
    } else {
        emit_mov_imm64(a, SCRATCH, u64::from(offset));
        a.emit(encode::add(Size::X, rd, rn, SCRATCH, encode::Shift::Lsl, 0));
    }
}

/// Emit `ldr Xt, [rn, #offset]` safely for any byte offset divisible by 8.
pub fn emit_ldr_x(a: &mut Asm, rt: Reg, rn: Reg, offset: u32) {
    assert!(offset.is_multiple_of(8));
    if offset <= 32760 {
        a.emit(encode::ldr(Size::X, rt, rn, offset));
    } else {
        emit_add_u32(a, SCRATCH, rn, offset);
        a.emit(encode::ldr(Size::X, rt, SCRATCH, 0));
    }
}

/// Emit `str Xt, [rn, #offset]` safely for any byte offset divisible by 8.
pub fn emit_str_x(a: &mut Asm, rt: Reg, rn: Reg, offset: u32) {
    assert!(offset.is_multiple_of(8));
    if offset <= 32760 {
        a.emit(encode::str(Size::X, rt, rn, offset));
    } else {
        emit_add_u32(a, SCRATCH, rn, offset);
        a.emit(encode::str(Size::X, rt, SCRATCH, 0));
    }
}

/// Emit entry trampoline:
/// `extern "C" fn(rt: *mut Amd64Runtime, target: *const u32, budget: i64) -> i64`.
pub fn emit_entry_trampoline() -> Vec<u32> {
    let mut a = Asm::new();
    // Save callee-saved GPRs x19..=x30 (96 bytes) and Q8..=Q15 (128 bytes).
    a.emit(encode::sub_imm(Size::X, SP, SP, 224, false));
    for i in 0..6u8 {
        a.emit(encode::stp(
            Size::X,
            Index::Offset,
            Reg::new(19 + i * 2),
            Reg::new(20 + i * 2),
            SP,
            (i as i32) * 16,
        ));
    }
    for i in 0..4u8 {
        a.emit(encode::stp_v(
            VSize::Q,
            Index::Offset,
            VReg::new(8 + i * 2),
            VReg::new(9 + i * 2),
            SP,
            96 + (i as i32) * 32,
        ));
    }

    a.emit(encode::mov(Size::X, RT_REG, Reg::new(0)));
    a.emit(encode::mov(Size::X, COUNTDOWN_REG, Reg::new(2)));
    a.emit(encode::mov(Size::X, VAL_REG, Reg::new(1))); // entry target
    emit_ldr_x(&mut a, STATE_REG, RT_REG, RT_OFF_STATE);

    // Load all 16 AMD64 GPRs from ScalarState.regs.
    for i in (0..16u8).step_by(2) {
        a.emit(encode::ldp(
            Size::X,
            Index::Offset,
            gpr_reg(i),
            gpr_reg(i + 1),
            STATE_REG,
            (STATE_OFF_REGS + u32::from(i) * 8) as i32,
        ));
    }
    // Load RFLAGS into x14.
    a.emit(encode::ldr(
        Size::X,
        RFLAGS_REG,
        STATE_REG,
        STATE_OFF_RFLAGS,
    ));
    // Load XMM0..=XMM15 into v0..=v15.
    for i in (0..16u8).step_by(2) {
        a.emit(encode::ldp_v(
            VSize::Q,
            Index::Offset,
            xmm_reg(i),
            xmm_reg(i + 1),
            STATE_REG,
            (STATE_OFF_XMM + u32::from(i) * 16) as i32,
        ));
    }
    a.emit(encode::br(VAL_REG));
    a.finish()
}

/// Emit exit trampoline. Expects:
/// `x0 = Amd64Exit`, `x1 = exit_rip`, `x2 = exit_inst_idx`, `x3 = exit_block_id`.
pub fn emit_exit_trampoline() -> Vec<u32> {
    let mut a = Asm::new();
    // Save exit metadata in runtime.
    a.emit(encode::str(
        Size::W,
        Reg::new(0),
        RT_REG,
        RT_OFF_EXIT_REASON,
    ));
    a.emit(encode::str(
        Size::W,
        Reg::new(2),
        RT_REG,
        RT_OFF_EXIT_INST_IDX,
    ));
    a.emit(encode::str(
        Size::W,
        Reg::new(3),
        RT_REG,
        RT_OFF_EXIT_BLOCK_ID,
    ));
    a.emit(encode::str(Size::X, Reg::new(1), RT_REG, RT_OFF_EXIT_RIP));

    // Publish all 16 GPRs, RIP, RFLAGS and all 16 XMMs back into ScalarState.
    for i in (0..16u8).step_by(2) {
        a.emit(encode::stp(
            Size::X,
            Index::Offset,
            gpr_reg(i),
            gpr_reg(i + 1),
            STATE_REG,
            (STATE_OFF_REGS + u32::from(i) * 8) as i32,
        ));
    }
    a.emit(encode::str(Size::X, Reg::new(1), STATE_REG, STATE_OFF_RIP));
    a.emit(encode::str(
        Size::X,
        RFLAGS_REG,
        STATE_REG,
        STATE_OFF_RFLAGS,
    ));
    for i in (0..16u8).step_by(2) {
        a.emit(encode::stp_v(
            VSize::Q,
            Index::Offset,
            xmm_reg(i),
            xmm_reg(i + 1),
            STATE_REG,
            (STATE_OFF_XMM + u32::from(i) * 16) as i32,
        ));
    }

    // Return remaining countdown in x0.
    a.emit(encode::mov(Size::X, Reg::new(0), COUNTDOWN_REG));

    // Restore Q8..=Q15 and x19..=x30.
    for i in 0..4u8 {
        a.emit(encode::ldp_v(
            VSize::Q,
            Index::Offset,
            VReg::new(8 + i * 2),
            VReg::new(9 + i * 2),
            SP,
            96 + (i as i32) * 32,
        ));
    }
    for i in 0..6u8 {
        a.emit(encode::ldp(
            Size::X,
            Index::Offset,
            Reg::new(19 + i * 2),
            Reg::new(20 + i * 2),
            SP,
            (i as i32) * 16,
        ));
    }
    a.emit(encode::add_imm(Size::X, SP, SP, 224, false));
    a.emit(encode::ret(Reg::LR));
    a.finish()
}

/// Emit shared slow-memory read trampoline wrapping `mem_read_slow` with full
/// caller-saved GPR + XMM/vector state preservation.
pub fn emit_mem_read_trampoline() -> Vec<u32> {
    let mut a = Asm::new();
    emit_save_and_call_helper(&mut a, RT_OFF_MEM_READ_SLOW, true);
    a.emit(encode::ret(Reg::LR));
    a.finish()
}

/// Emit shared slow-memory write trampoline wrapping `mem_write_slow` with full
/// caller-saved GPR + XMM/vector state preservation.
pub fn emit_mem_write_trampoline() -> Vec<u32> {
    let mut a = Asm::new();
    emit_save_and_call_helper(&mut a, RT_OFF_MEM_WRITE_SLOW, true);
    a.emit(encode::ret(Reg::LR));
    a.finish()
}

extern "C" fn default_kernel_helper(_rt: *mut Amd64Runtime, _slot: u32, _remaining: i64) -> i64 {
    0
}

/// Emit shared native-kernel trampoline called at the entry of a directly linked
/// accelerated self-loop. Flushes resident guest state into `ScalarState`, invokes
/// `rt.kernel_helper(rt, slot, remaining) -> retired`, decrements `COUNTDOWN_REG`,
/// reloads resident guest state, and returns to execute the trailing JIT iteration.
pub fn emit_kernel_trampoline() -> Vec<u32> {
    let mut a = Asm::new();
    a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
    a.emit(encode::str(Size::X, Reg::LR, SP, 0));

    for i in (0..16u8).step_by(2) {
        a.emit(encode::stp(
            Size::X,
            Index::Offset,
            gpr_reg(i),
            gpr_reg(i + 1),
            STATE_REG,
            (STATE_OFF_REGS + u32::from(i) * 8) as i32,
        ));
    }
    a.emit(encode::str(
        Size::X,
        RFLAGS_REG,
        STATE_REG,
        STATE_OFF_RFLAGS,
    ));
    for i in (0..16u8).step_by(2) {
        a.emit(encode::stp_v(
            VSize::Q,
            Index::Offset,
            xmm_reg(i),
            xmm_reg(i + 1),
            STATE_REG,
            (STATE_OFF_XMM + u32::from(i) * 16) as i32,
        ));
    }

    a.emit(encode::mov(Size::X, Reg::new(1), Reg::new(0)));
    a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
    a.emit(encode::mov(Size::X, Reg::new(2), COUNTDOWN_REG));
    emit_ldr_x(&mut a, VAL_REG, RT_REG, RT_OFF_KERNEL_HELPER);
    a.emit(encode::blr(VAL_REG));
    a.emit(encode::sub(
        Size::X,
        COUNTDOWN_REG,
        COUNTDOWN_REG,
        Reg::new(0),
        encode::Shift::Lsl,
        0,
    ));

    for i in (0..16u8).step_by(2) {
        a.emit(encode::ldp(
            Size::X,
            Index::Offset,
            gpr_reg(i),
            gpr_reg(i + 1),
            STATE_REG,
            (STATE_OFF_REGS + u32::from(i) * 8) as i32,
        ));
    }
    a.emit(encode::ldr(
        Size::X,
        RFLAGS_REG,
        STATE_REG,
        STATE_OFF_RFLAGS,
    ));
    for i in (0..16u8).step_by(2) {
        a.emit(encode::ldp_v(
            VSize::Q,
            Index::Offset,
            xmm_reg(i),
            xmm_reg(i + 1),
            STATE_REG,
            (STATE_OFF_XMM + u32::from(i) * 16) as i32,
        ));
    }

    a.emit(encode::ldr(Size::X, Reg::LR, SP, 0));
    a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
    a.emit(encode::ret(Reg::LR));
    a.finish()
}

/// Emit a tail-jump to `rt.exit_trampoline` with exit metadata.
pub fn emit_jump_exit(a: &mut Asm, reason: Amd64Exit, rip: u64, inst_idx: u32, block_id: u32) {
    emit_mov_imm64(a, Reg::new(0), reason as u64);
    emit_mov_imm64(a, Reg::new(1), rip);
    emit_mov_imm64(a, Reg::new(2), u64::from(inst_idx));
    a.record_id_site();
    emit_mov_imm64(a, Reg::new(3), u64::from(block_id));
    emit_ldr_x(a, VAL_REG, RT_REG, RT_OFF_EXIT_TRAMPOLINE);
    a.emit(encode::br(VAL_REG));
}

/// Emit a tail-jump to `rt.exit_trampoline` with dynamic `rip` already in `rip_reg`
/// (must not alias `x0`, `x2`, `x3`, `VAL_REG`).
pub fn emit_jump_exit_dyn_rip(
    a: &mut Asm,
    reason: Amd64Exit,
    rip_reg: Reg,
    inst_idx: u32,
    block_id: u32,
) {
    if rip_reg != Reg::new(1) {
        a.emit(encode::mov(Size::X, Reg::new(1), rip_reg));
    }
    emit_mov_imm64(a, Reg::new(0), reason as u64);
    emit_mov_imm64(a, Reg::new(2), u64::from(inst_idx));
    a.record_id_site();
    emit_mov_imm64(a, Reg::new(3), u64::from(block_id));
    emit_ldr_x(a, VAL_REG, RT_REG, RT_OFF_EXIT_TRAMPOLINE);
    a.emit(encode::br(VAL_REG));
}

/// Save caller-saved resident AMD64 state (`x4..=x5`, `R8..=R15`, `RFLAGS`, `LR`,
/// `XMM0..=XMM15`, and Tier-2 extra vector pool `v20..=v31`) around a C helper call.
/// Arguments must already be in `x0..=x5`, helper pointer in `VAL_REG`.
pub fn emit_save_and_call_helper(a: &mut Asm, helper_ptr_offset: u32, save_xmm: bool) {
    let frame = if save_xmm { 560 } else { 112 };
    a.emit(encode::sub_imm(Size::X, SP, SP, frame, false));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        Reg::new(6),
        Reg::new(7),
        SP,
        0,
    ));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        Reg::new(8),
        Reg::new(9),
        SP,
        16,
    ));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        Reg::new(10),
        Reg::new(11),
        SP,
        32,
    ));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        Reg::new(12),
        Reg::new(13),
        SP,
        48,
    ));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        RFLAGS_REG,
        Reg::LR,
        SP,
        64,
    ));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        ADDR_REG,
        VAL_REG,
        SP,
        80,
    ));
    a.emit(encode::stp(
        Size::X,
        Index::Offset,
        Reg::new(4),
        Reg::new(5),
        SP,
        96,
    ));
    if save_xmm {
        for i in (0..16u8).step_by(2) {
            a.emit(encode::stp_v(
                VSize::Q,
                Index::Offset,
                xmm_reg(i),
                xmm_reg(i + 1),
                SP,
                112 + (i as i32) * 16,
            ));
        }
        for i in (0..12u8).step_by(2) {
            a.emit(encode::stp_v(
                VSize::Q,
                Index::Offset,
                VReg::new(20 + i),
                VReg::new(21 + i),
                SP,
                368 + (i as i32) * 16,
            ));
        }
    }
    emit_ldr_x(a, VAL_REG, RT_REG, helper_ptr_offset);
    a.emit(encode::blr(VAL_REG));
    if save_xmm {
        for i in (0..12u8).step_by(2) {
            a.emit(encode::ldp_v(
                VSize::Q,
                Index::Offset,
                VReg::new(20 + i),
                VReg::new(21 + i),
                SP,
                368 + (i as i32) * 16,
            ));
        }
        for i in (0..16u8).step_by(2) {
            a.emit(encode::ldp_v(
                VSize::Q,
                Index::Offset,
                xmm_reg(i),
                xmm_reg(i + 1),
                SP,
                112 + (i as i32) * 16,
            ));
        }
    }
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(4),
        Reg::new(5),
        SP,
        96,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        ADDR_REG,
        VAL_REG,
        SP,
        80,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        RFLAGS_REG,
        Reg::LR,
        SP,
        64,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(12),
        Reg::new(13),
        SP,
        48,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(10),
        Reg::new(11),
        SP,
        32,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(8),
        Reg::new(9),
        SP,
        16,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(6),
        Reg::new(7),
        SP,
        0,
    ));
    a.emit(encode::add_imm(Size::X, SP, SP, frame, false));
}
