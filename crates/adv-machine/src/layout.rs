//! Guest address-space layout for the host-owned regions.
//!
//! Guest allocations without a base (VirtualAlloc, thread stacks) fill the
//! user range bottom-up from its lowest granule, as on Windows; the host's own
//! reservations fill it top-down (see `vm`).
//! The main image is mapped before them (see `adv_nt::process`), and images
//! that find their preferred base taken are relocated, as on Windows. Host code
//! and tables live at 0x7e00_0000.., and the TEB/PEB sit where Windows puts them.

pub const PAGE: u32 = 0x1000;
/// Windows' allocation granularity; VirtualAlloc and stacks are aligned to this.
pub const GRANULE: u32 = 0x1_0000;

/// Dynamic allocations (heaps, stacks, VirtualAlloc, resource DLL mappings),
/// from Windows' lowest user address (`MM_LOWEST_USER_ADDRESS`). Guest code
/// relies on what Windows leaves free: a protector can probe an address it
/// expects to be unmapped in a process this young.
pub const DYN_START: u32 = GRANULE;
pub const DYN_END: u32 = 0x7000_0000;

/// Hookable host thunks with a relocatable trap token, one per 32-byte slot.
pub const THUNK_BASE: u32 = 0x7e00_0000;
pub const THUNK_STRIDE: u32 = 32;
pub const THUNK_CAP: u32 = 0x4000;
pub const THUNK_SIZE: u32 = THUNK_STRIDE * THUNK_CAP;

/// Native-semantics guest implementations that thunks jump to.
pub const GUEST_CODE_BASE: u32 = THUNK_BASE + THUNK_SIZE;
pub const GUEST_CODE_SIZE: u32 = 0x4_0000;
/// Writable guest probe counters, separate from executable bodies.
pub const GUEST_COUNTS_BASE: u32 = GUEST_CODE_BASE + GUEST_CODE_SIZE;
pub const GUEST_COUNTS_SIZE: u32 = 0x4_0000;

/// Where a parked guest's EIP points. Mapped, never executed.
pub const PARK_ADDR: u32 = 0x7e10_0000;
/// One guest-owned page for GDT and IDT descriptor state.
pub const GDT_ADDR: u32 = 0x7e11_0000;

/// Reserved arena for guest-readable synthetic system PE images. Modules use
/// as many granules as their complete export tables require.
pub const HOST_MODULE_BASE: u32 = 0x7e40_0000;
// Full CRT versions and their API-set contracts need more than 64 granules.
// This stays below the separate TEB/PEB range and outside guest image space.
pub const HOST_MODULE_CAP: u32 = 0x100;
/// OS loader records have their own arena so loading metadata cannot consume a
/// guest DLL's preferred base in the ordinary VirtualAlloc range.
pub const LDR_BASE: u32 = 0x7e20_0000;
pub const LDR_SIZE: u32 = 0x20_0000;

const TEB_REGION_START: u32 = 0x7ff0_0000;

/// Regions the host owns; reserved in the VM so images never load over them.
pub const RESERVED: &[(u32, u32)] = &[
    (0, 0x1_0000),           // null guard
    (THUNK_BASE, 0x20_0000), // thunks, park page, GDT/IDT
    (LDR_BASE, LDR_SIZE),
    (HOST_MODULE_BASE, HOST_MODULE_CAP * GRANULE),
    (TEB_REGION_START, 0x10_0000), // TEBs, PEB, KUSER_SHARED_DATA
];

pub const PEB_ADDR: u32 = 0x7ffd_f000;
/// TEB of execution storage slot `i` is at `TEB_TOP - i * PAGE`, or in
/// blocks of more pages, [`teb_block_addr`].
pub const TEB_TOP: u32 = PEB_ADDR - PAGE;
/// Maximum concurrent guest contexts. The reserved TEB area holds the first
/// [`teb_capacity`] slots; further contexts allocate TEB blocks from the guest
/// arena.
pub const MAX_CONTEXTS: u32 = 1_024;

pub const fn teb_capacity(pages: u32) -> u32 {
    (PEB_ADDR - TEB_REGION_START) / (pages * PAGE)
}

pub const DEFAULT_STACK: u32 = 0x10_0000;

pub const fn thunk_addr(index: u32) -> u32 {
    THUNK_BASE + index * THUNK_STRIDE
}

pub const fn teb_addr(ctx: u32) -> u32 {
    teb_block_addr(ctx, 1)
}

/// The TEB of slot `ctx` when each slot holds `pages` pages: the TEB
/// starts the block, and the blocks end at the page above `TEB_TOP`.
pub const fn teb_block_addr(ctx: u32, pages: u32) -> u32 {
    TEB_TOP - (ctx * pages + pages - 1) * PAGE
}

/// TEB/NT_TIB field offsets (x86).
pub mod teb {
    pub const EXCEPTION_LIST: u32 = 0x00;
    pub const STACK_BASE: u32 = 0x04;
    pub const STACK_LIMIT: u32 = 0x08;
    pub const SELF: u32 = 0x18;
    pub const PROCESS_ID: u32 = 0x20;
    pub const THREAD_ID: u32 = 0x24;
    pub const TLS_POINTER: u32 = 0x2c;
    pub const PEB: u32 = 0x30;
    pub const LAST_ERROR: u32 = 0x34;
    pub const TLS_SLOTS: u32 = 0xe10;
    pub const TLS_SLOT_COUNT: u32 = 64;
    /// Synthetic: nonzero FLS values of the low indices, for the guest-code
    /// FlsGetValue, in the GdiTebBatch buffer that host GDI never uses.
    pub const FLS_SLOTS: u32 = 0x200;
    pub const FLS_SLOT_COUNT: u32 = 256;
    /// Synthetic private extension after modeled Windows fields.
    pub const AUDIO_GUEST: u32 = 0xffc;
}

/// PEB field offsets (x86).
pub mod peb {
    pub const IMAGE_BASE: u32 = 0x08;
    pub const PROCESS_PARAMETERS: u32 = 0x10;
    pub const PROCESS_HEAP: u32 = 0x18;
    pub const FAST_PEB_LOCK: u32 = 0x1c;
    pub const OS_MAJOR_VERSION: u32 = 0xa4;
    pub const OS_MINOR_VERSION: u32 = 0xa8;
    pub const OS_BUILD_NUMBER: u32 = 0xac;
    pub const OS_CSD_VERSION: u32 = 0xae;
    pub const OS_PLATFORM_ID: u32 = 0xb0;
    /// UNICODE_STRING, the service pack string RtlGetVersion reports.
    pub const CSD_VERSION: u32 = 0x1f0;
    /// Its buffer, in the PEB page past the Windows 7 x86 structure.
    pub const CSD_BUFFER: u32 = 0x800;
}
