//! The execution thread's runtime context and its generated-code ABI.
//!
//! Fixed entry inputs occupy the first cache line. Each admitted execution
//! gets a private runtime with its own countdown, exit and recovery data.
//! Compile-time offsets let the emitters use the same layout as the owner.

use std::mem::offset_of;

use adv_cpu_core::{CpuState, floating::ValueFrame};
#[cfg(native)]
use adv_cpu_core::{IndirectBranch, IndirectBranchKind, Memory};

use crate::asm::Asm;
use crate::encode::Size::W;
use crate::encode::*;

/// What `x29` points at while translated code runs. The fixed entry inputs
/// and the saved host SP occupy the first cache line.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct Runtime {
    pub cpu: *mut CpuState,
    /// Guest window base, 4 GiB aligned: `x27`.
    pub window: u64,
    /// Entry shadow stack (also used during dispatch) or worker data alias.
    pub shadow: u64,
    /// Initial safepoint countdown: `x9`.
    pub countdown: u64,
    /// Host stack pointer inside `enter`'s frame, for helpers and `exit`.
    pub host_sp: u64,
    /// `helper(runtime, eip, link) -> unit or 0`, called by `dispatch`.
    pub helper: u64,
    /// Owner data for `helper`.
    pub owner: u64,
    /// The indirect table: 65536 entries of {guest EIP, unit}.
    pub table: u64,
    /// The empty shadow stack.
    pub shadow_top: u64,
    /// Where `shadow_reset` resumes.
    pub resume: u64,
    /// Performs checked scalar accesses and transfers vectors through the
    /// operand frame. A refusal returns the recovery registers and continuation.
    pub access: u64,
    /// The page class table: a byte per guest page, its permissions as
    /// `Memory::native_permissions` has them.
    pub classes: u64,
    /// The ordinary-memory alias and raw permission table, biased to guest zero.
    pub alias: u64,
    pub alias_classes: u64,
    /// Read, write and observed-code masks in groups of 64 guest pages.
    pub plain_pages: u64,
    pub memory_base: u32,
    pub memory_pages: u32,
    /// Read the owning bridge's timestamp without publishing guest state.
    pub timestamp: u64,
    /// `lookup_miss(runtime, eip, branch) -> unit or 0`.
    pub lookup_miss: u64,
    /// `call(runtime, site, countdown) -> status`, called by `call` for
    /// a host call whose site packs EIP, thunk, INT length and recognition:
    /// zero resumes and nonzero carries an exit plus one.
    pub call: u64,
    /// `Memory::code_lines`, biased to guest zero: which 64-byte lines of
    /// each page hold watched code.
    pub code_lines: u64,
    #[cfg(test)]
    pub channel_batches: u64,
    #[cfg(test)]
    pub native_batches: u64,
    #[cfg(test)]
    pub vector_regions: u64,
    /// What direct bodies receive in x0: the window and `classes`.
    pub body: adv_cpu_core::body::BodyContext,
    pub body_value: u32,
    pub body_stack: u32,
    /// Whether proved spin backedges can hand off this execution turn.
    pub spin_yield: u32,
    /// Read at exhausted computation budgets only.
    pub recall: u64,
    pub recall_mask: u32,
    pub computation_pending: u64,
    pub computation_pending_mask: u32,
    pub completed: u64,
    /// The most `completed` an optimized form refills to; past it a
    /// checkpoint leaves, so the owner's run stays within its fuel.
    pub completed_limit: u64,
    /// Nonzero: the proved form leaves when this many returns to its head
    /// have counted it down to zero.
    pub head_exit: u32,
    /// Worker checkpoints that deferred recall to the head. For the owner,
    /// nonzero when a resident checkpoint left for pending work.
    pub deferred: u32,
    /// Optimized entry parameters, one 16-byte cell per `Func::entry` source.
    pub opt_params: u64,
    /// Fixed-offset scratch that belongs to this generated invocation.
    pub recovery: Recovery,
    /// Nonzero while the owner has a REP continuation.
    pub rep_pending: u32,
    /// The machine's `OfferGate` that head entry blocks read (A64-OPT-8).
    pub offer_gate: u64,
    /// Owner access stub entry that preserves optimized register values.
    pub resident_access: u64,
    /// An observation or a stable patch that returns to the live unit.
    pub plan_observation: u64,
    pub resident_entry_counter: u64,
    pub resident_crossing_counter: u64,
    pub(crate) value: u64,
    pub(crate) value_access: u64,
    pub(crate) locked_access: u64,
    pub(crate) value_frame: ValueFrame,
    /// Absolute-page read and write denial summaries.
    pub window_spans: [u64; 2],
    pub scope_frame: [u32; SCOPE_CELLS],
    /// Scoped chunk's actual MMX writes, plus its TOP and tag change.
    pub scope_written: u32,
    /// Bytes actually written in the scoped chunk, four bits per GPR.
    pub scope_gpr_written: u32,
    pub row_work: u32,
    pub row_count: u32,
    pub row_suppressed: u64,
    /// Generated FP telemetry counters, flushed into `Diagnostics::fp` after
    /// each run. Placed at the end so all architectural `Runtime` field offsets
    /// remain unchanged.
    pub fp: FpCounters,
    /// Host FPCR captured on root entry (`enter`/`opt_enter`) and restored on
    /// root exits and non-`FpClean` host calls (A64F-FP-5).
    pub host_fpcr: u32,
    /// Shadow of the currently active hardware FPCR on this host thread.
    pub active_fpcr: u32,
    /// Ownership of live hardware FPSR sticky bits (`FPSR_CLEAN` or `FPSR_SSE_LIVE`).
    pub fpsr_owner: u8,
    /// Canonical owner exit stub, used by interrupted resident checkpoints.
    pub(crate) resident_checkpoint_exit: usize,
    /// Whether an inner loop of a resident form renewed the slice since the
    /// form last checked that its accesses stay apart (A64-OPT-3).
    pub slice_renewed: u32,
}

/// Generated-code FP counters owned by one execution `Runtime` (owner or worker).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FpCounters {
    /// Host `msr fpcr` writes performed by translated code.
    pub fpcr_writes: u64,
    /// Host `mrs fpsr` reads performed by translated code.
    pub fpsr_reads: u64,
    /// Lazy or slow-path FPSR folds into `CpuState::mxcsr`.
    pub fpsr_folds: u64,
    /// Host-call or cross-domain FPSR isolations.
    pub fpsr_isolations: u64,
    /// Completed FP fast-path operations / vector strips.
    pub fast_completions: u64,
    /// Completed FP vector strips (past admission and pre-store validation).
    pub vector_strips: u64,
    /// Speculative FP vector strip validation bailouts (replayed in scalar tail).
    pub strip_bails: u64,
    /// Scalar iterations replayed due to speculative FP vector strip bailouts.
    pub strip_replays: u64,
}

impl FpCounters {
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    pub fn merge(&mut self, other: Self) {
        self.fpcr_writes += other.fpcr_writes;
        self.fpsr_reads += other.fpsr_reads;
        self.fpsr_folds += other.fpsr_folds;
        self.fpsr_isolations += other.fpsr_isolations;
        self.fast_completions += other.fast_completions;
        self.vector_strips += other.vector_strips;
        self.strip_bails += other.strip_bails;
        self.strip_replays += other.strip_replays;
    }
}

const _: () = assert!(offset_of!(Runtime, host_sp) + size_of::<u64>() <= 64);
const _: () = assert!(size_of::<Runtime>() <= 0x1000);

impl Runtime {
    pub fn new(cpu: *mut CpuState, window: u64) -> Self {
        assert_eq!(window % (1 << 32), 0, "the window is 4 GiB aligned");
        Self {
            call: 0,
            timestamp: 0,
            #[cfg(test)]
            channel_batches: 0,
            #[cfg(test)]
            native_batches: 0,
            #[cfg(test)]
            vector_regions: 0,
            fp: FpCounters::default(),
            host_fpcr: 0,
            active_fpcr: 0,
            fpsr_owner: FPSR_CLEAN,
            resident_checkpoint_exit: 0,
            cpu,
            window,
            shadow: 0,
            countdown: u64::MAX >> 1,
            host_sp: 0,
            helper: 0,
            owner: 0,
            table: 0,
            shadow_top: 0,
            resume: 0,
            access: 0,
            classes: 0,
            alias: 0,
            alias_classes: 0,
            plain_pages: 0,
            memory_base: 0,
            memory_pages: 0,
            code_lines: 0,
            lookup_miss: 0,
            body: adv_cpu_core::body::BodyContext::default(),
            body_value: 0,
            body_stack: 0,
            spin_yield: 0,
            recall: 0,
            recall_mask: 0,
            computation_pending: 0,
            computation_pending_mask: 0,
            completed: 0,
            completed_limit: u64::MAX,
            head_exit: 0,
            deferred: 0,
            slice_renewed: 0,
            opt_params: 0,
            recovery: Recovery::default(),
            rep_pending: 0,
            offer_gate: 0,
            resident_access: 0,
            plan_observation: 0,
            resident_entry_counter: 0,
            resident_crossing_counter: 0,
            value: 0,
            value_access: 0,
            locked_access: 0,
            value_frame: ValueFrame::default(),
            window_spans: [0; 2],
            scope_frame: [0; SCOPE_CELLS],
            scope_written: 0,
            scope_gpr_written: 0,
            row_work: 0,
            row_count: 0,
            row_suppressed: 0,
        }
    }
}

/// Host state shared by optimized exits and signal-context capture.
#[repr(C)]
#[derive(Clone, Debug, Default)]
pub struct RegisterDump {
    pub x: [u64; 31],
    pub v: [u128; 32],
    pub sp: u64,
}

/// Raw Tier-1 registers that recovery may need at an inline entry.
#[repr(C)]
#[derive(Debug, Default)]
pub struct OptEntryState {
    pub regs: [u32; 8],
    pub nzcv: u64,
    pub pf: u64,
    pub af: u64,
    pub df: u64,
}

/// Registers used by a precise fault's side-table recipe.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct FaultRegisters {
    pub simd: [[u8; 16]; 16],
    pub temps: [u64; 2],
}

#[cfg(native)]
#[repr(C)]
pub(crate) struct AccessResult {
    /// The loaded scalar, or the x87 publication continuation on refusal.
    pub value: u64,
    /// Null on success. On refusal the checked-access stub captures registers here.
    pub recovery: *mut FaultRegisters,
}

/// Optimized recovery payload. Generated code copies spills out before
/// unwinding its stack. Only a recovery exit exposes this data to Rust.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Recovery {
    pub entry: OptEntryState,
    pub dump: RegisterDump,
    pub saved: u64,
    pub cells: u64,
    pub record: u32,
    pub recalled: u32,
    pub head: u32,
    pub version: u32,
    pub detail: u64,
}

/// An event at a precise guest instruction boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Instruction fetch failed or the encoding was invalid.
    Fetch,
    /// TF or RF requires an exact instruction boundary.
    DebugFlags,
    /// The fault capture and side table identify the instruction to replay.
    Replay,
    CheckedAccess,
    /// A waiting x87 instruction has an unmasked exception pending.
    PendingX87,
    /// An event answered by the guest system profile.
    System,
    /// An architectural exception, with any state changes already committed.
    Exception(u8),
    /// A core semantic gap, with the decoded instruction form.
    Unsupported(u16),
    /// A software interrupt completed; the owner supplies the trap action.
    Software {
        vector: u8,
        len: u8,
    },
}

/// A plan decision that must be applied after leaving generated code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanEvent {
    BodyStack,
    ResidentRecovery,
    DiscoverBackEdge,
    EnvironmentMiss,
    DomainGuardMiss,
    OfferReady,
    /// A proved row domain at its canonical resident entry.
    ResidentSplitOffer(u8),
    RowTargetMiss,
    RowGuardMiss,
    /// The high word names the resident head, independently of the exit EIP.
    Probation(u8),
    /// A detached computation transferred indirectly. The high word holds the source EIP.
    WorkerBranch(u8),
}

#[cfg(native)]
impl PlanEvent {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::BodyStack => "body_stack",
            Self::ResidentRecovery => "resident_recovery",
            Self::DiscoverBackEdge => "external_discovery",
            Self::EnvironmentMiss => "environment_miss",
            Self::DomainGuardMiss => "domain_guard_miss",
            Self::OfferReady => "offer_ready",
            Self::ResidentSplitOffer(_) => "resident_split_offer",
            Self::RowTargetMiss => "row_target_miss",
            Self::RowGuardMiss => "row_guard_miss",
            Self::Probation(_) => "probation",
            Self::WorkerBranch(_) => "worker_branch",
        }
    }
}

pub(crate) const DISCOVER_INTERNAL: u16 = 0;
pub(crate) const RESIDENT_LINK_SAMPLE: u16 = 1;
#[cfg(native)]
pub(crate) const RESIDENT_VERSION_MISS: u16 = 3;
#[cfg(native)]
pub(crate) const CHECK_OFFER: u16 = 2;

/// The generated entry point's return registers, x0 through x3.
#[cfg(native)]
pub(crate) struct RawExit {
    pub reason: u64,
    /// The countdown minus completed refills, which can wrap below zero.
    pub remaining: u64,
    pub shadow: u64,
    pub deferred: u64,
}

#[cfg(native)]
#[derive(Clone, Copy)]
pub(crate) struct Enter(pub usize);

#[cfg(native)]
impl Enter {
    /// Enters a published stub and unit with the platform call-preserved map.
    pub(crate) unsafe fn run(self, runtime: *mut Runtime, unit: usize) -> RawExit {
        let (reason, remaining, shadow, deferred);
        // SAFETY: the caller keeps the generated code and runtime live. Both
        // entry stubs preserve the C ABI and return four caller-saved words.
        unsafe {
            std::arch::asm!(
                "blr x16",
                in("x16") self.0,
                inlateout("x0") runtime => reason,
                inlateout("x1") unit => remaining,
                lateout("x2") shadow,
                lateout("x3") deferred,
                clobber_abi("C"),
            );
        }
        RawExit {
            reason,
            remaining,
            shadow,
            deferred,
        }
    }
}

pub(crate) const REP_BUDGET: u16 = 0x3000;
pub(crate) const VALUE_MODEL_DISPATCH: u16 = 1;

#[cfg(native)]
impl RawExit {
    pub(crate) fn commit_repeat(&self, cpu: &mut CpuState) {
        if self.reason as u32 & !0xff == u32::from(REP_BUDGET) {
            adv_cpu_core::strings::commit_budget_compare(
                cpu,
                self.reason as u8,
                (self.reason >> 32) as u32,
            );
        }
    }
}

/// Why translated code returned to the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// Look up or translate the unit at EIP.
    Dispatch,
    Plan(PlanEvent),
    Event(Event),
    /// A completed service call requests an execution-owner yield.
    Yield,
    /// A completed spin backedge requests a productive handoff.
    Reschedule,
    Recall,
    Computation,
    /// An ordinary unit exhausted its instruction budget at EIP. The owner
    /// samples EIP, then dispatches.
    Budget,
    /// An optimized record and register dump await materialization.
    Optimized,
    /// Owner dispatch selected a first visit in the core interpreter.
    FirstVisit,
    /// Owner dispatch selected a mapping whose writes cannot invalidate code.
    Untracked,
}

impl Exit {
    pub const fn word(self) -> u16 {
        match self {
            Self::Event(Event::Fetch) => 0,
            Self::Dispatch => 1,
            Self::Event(Event::Replay) => 2,
            Self::Event(Event::DebugFlags) => 3,
            Self::Yield => 4,
            Self::Reschedule => 5,
            Self::Recall => 6,
            Self::Computation => 7,
            Self::Budget => 8,
            Self::Optimized => 9,
            Self::FirstVisit => 10,
            Self::Untracked => 15,
            Self::Event(Event::PendingX87) => 11,
            Self::Plan(PlanEvent::BodyStack) => 12,
            Self::Plan(PlanEvent::ResidentRecovery) => 15,
            Self::Plan(PlanEvent::DiscoverBackEdge) => 16,
            Self::Plan(PlanEvent::EnvironmentMiss) => 18,
            Self::Plan(PlanEvent::OfferReady) => 19,
            Self::Plan(PlanEvent::RowTargetMiss) => 20,
            Self::Plan(PlanEvent::RowGuardMiss) => 21,
            Self::Plan(PlanEvent::DomainGuardMiss) => 22,
            Self::Plan(PlanEvent::ResidentSplitOffer(version)) => 0x4200 | version as u16,
            Self::Plan(PlanEvent::Probation(version)) => 0x4100 | version as u16,
            Self::Plan(PlanEvent::WorkerBranch(kind)) => 0x4000 | kind as u16,
            Self::Event(Event::CheckedAccess) => 13,
            Self::Event(Event::System) => 14,
            Self::Event(Event::Exception(vector)) => 0x100 | vector as u16,
            Self::Event(Event::Unsupported(code)) => 0x8000 | code,
            Self::Event(Event::Software { vector, len }) => {
                0x2000 | (len as u16) << 8 | vector as u16
            }
        }
    }

    pub const fn raw(self) -> u32 {
        self.word() as u32
    }

    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Event(Event::Fetch)),
            3 => Some(Self::Event(Event::DebugFlags)),
            1 => Some(Self::Dispatch),
            2 => Some(Self::Event(Event::Replay)),
            4 => Some(Self::Yield),
            5 => Some(Self::Reschedule),
            6 => Some(Self::Recall),
            7 => Some(Self::Computation),
            8 => Some(Self::Budget),
            9 => Some(Self::Optimized),
            11 => Some(Self::Event(Event::PendingX87)),
            12 => Some(Self::Plan(PlanEvent::BodyStack)),
            13 => Some(Self::Event(Event::CheckedAccess)),
            14 => Some(Self::Event(Event::System)),
            15 => Some(Self::Plan(PlanEvent::ResidentRecovery)),
            16 => Some(Self::Plan(PlanEvent::DiscoverBackEdge)),
            18 => Some(Self::Plan(PlanEvent::EnvironmentMiss)),
            19 => Some(Self::Plan(PlanEvent::OfferReady)),
            20 => Some(Self::Plan(PlanEvent::RowTargetMiss)),
            21 => Some(Self::Plan(PlanEvent::RowGuardMiss)),
            22 => Some(Self::Plan(PlanEvent::DomainGuardMiss)),
            0x100..=0x1ff => Some(Self::Event(Event::Exception(raw as u8))),
            0x8000..=0xffff => Some(Self::Event(Event::Unsupported((raw & 0x7fff) as u16))),
            0x2000..=0x2fff => Some(Self::Event(Event::Software {
                vector: raw as u8,
                len: (raw >> 8 & 15) as u8,
            })),
            0x3000..=0x30ff => Some(Self::Budget),
            0x4001..=0x4003 => Some(Self::Plan(PlanEvent::WorkerBranch(raw as u8))),
            0x4100..=0x41ff => Some(Self::Plan(PlanEvent::Probation(raw as u8))),
            0x4200..=0x42ff => Some(Self::Plan(PlanEvent::ResidentSplitOffer(raw as u8))),
            _ => None,
        }
    }
}

/// A saved guest CPU and its continuation between the owner and workers.
/// Identifies the worker that admitted a resident checkpoint.
#[cfg(native)]
#[derive(Clone, Copy)]
pub(crate) struct ScopedOffer {
    pub(crate) version: u8,
    pub(crate) row_work: u32,
    pub(crate) entry: usize,
    pub(crate) generation: u64,
}

/// The shadow return stack: entries of {host continuation, guest EIP}
/// growing down from sentinels that never match, over guard pages.
#[cfg(native)]
pub(crate) struct ShadowStack {
    base: usize,
    len: usize,
    guard: usize,
}

#[cfg(native)]
impl ShadowStack {
    const ENTRIES: usize = 1 << 16;

    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let guard = page.max(16 << 10);
        let len = guard + (Self::ENTRIES + SHADOW_SENTINELS) * 16;
        let len = len.next_multiple_of(page);
        // SAFETY: a fresh anonymous mapping.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err("cannot map the shadow stack".into());
        }
        let stack = Self {
            base: base as usize,
            len,
            guard,
        };
        // SAFETY: inside the mapping just made.
        let protected = unsafe {
            libc::mprotect(
                base.cast::<u8>().add(guard).cast(),
                len - guard,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if protected != 0 {
            return Err("cannot protect the shadow stack".into());
        }
        let top = stack.top() as *mut u64;
        for k in 0..SHADOW_SENTINELS {
            // SAFETY: the sentinels are the last entries of the mapping.
            unsafe {
                top.add(2 * k).write(0);
                top.add(2 * k + 1).write(u64::MAX);
            }
        }
        Ok(stack)
    }

    /// The empty stack pointer, just below the sentinels.
    pub(crate) fn top(&self) -> u64 {
        (self.base + self.len - SHADOW_SENTINELS * 16) as u64
    }

    pub(crate) fn guard(&self) -> (usize, usize) {
        (self.base, self.base + self.guard)
    }
}

#[cfg(native)]
impl Drop for ShadowStack {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made.
        unsafe { libc::munmap(self.base as *mut libc::c_void, self.len) };
    }
}

#[derive(Clone)]
pub struct ExecutionContext {
    pub(crate) cpu: CpuState,
    #[cfg(native)]
    pub(crate) offered: Option<(u32, Option<ScopedOffer>)>,
    #[cfg(native)]
    pub(crate) shadow: Option<SavedShadow>,
    pub(crate) resume: Option<(u32, Exit)>,
    pub(crate) fuel_debt: u64,
}

/// A suspended owner's return predictions in their own guarded mapping.
#[cfg(native)]
#[derive(Clone)]
pub(crate) struct SavedShadow {
    pub(crate) stack: std::sync::Arc<ShadowStack>,
    pub(crate) generation: std::sync::Arc<()>,
    pub(crate) pointer: u64,
}

impl ExecutionContext {
    pub fn cpu(&self) -> &CpuState {
        &self.cpu
    }

    pub fn cpu_mut(&mut self) -> &mut CpuState {
        &mut self.cpu
    }

    #[cfg(native)]
    pub(crate) fn has_resume(&self) -> bool {
        self.resume.is_some_and(|(pc, _)| pc == self.cpu.eip)
    }

    #[cfg(native)]
    pub(crate) fn scoped_offer(&self) -> Option<ScopedOffer> {
        self.offered.filter(|&(pc, _)| pc == self.cpu.eip)?.1
    }

    #[cfg(native)]
    pub(crate) fn finish_computation(&mut self, exit: Exit) {
        self.offered = (exit == Exit::Recall).then_some((self.cpu.eip, None));
        self.resume = matches!(exit, Exit::Event(_)).then_some((self.cpu.eip, exit));
    }
}

/// Number of sets in the 2-way set-associative indirect branch table.
pub const TABLE_SETS: usize = 1 << 15;

/// Associativity of the indirect branch table (2 ways × 16 B = 32 B per set,
/// so both ways share a single 64-byte L1D cache line).
pub const TABLE_WAYS: usize = 2;

/// Total indirect table entries (`TABLE_SETS * TABLE_WAYS`, 1 MiB).
pub const TABLE_LEN: usize = TABLE_SETS * TABLE_WAYS;

/// Set index of `eip` in the 2-way indirect table; folds high bits into the
/// low 15 bits.
pub const fn table_set(eip: u32) -> usize {
    ((eip ^ (eip >> 15)) as usize) & (TABLE_SETS - 1)
}

/// Base entry index (way 0) of `eip`'s set in the 2-way indirect table.
/// Way 1 lives at `table_slot(eip) + 1`.
pub const fn table_slot(eip: u32) -> usize {
    table_set(eip) * TABLE_WAYS
}

/// Shadow entries above the top that never match, for `ret_miss` to read.
pub const SHADOW_SENTINELS: usize = 4;

/// An `access` kind is the width in bytes, with these bits.
pub const ACCESS_STORE: u32 = 32;
pub const ACCESS_SIGNED: u32 = 64;

pub(crate) const fn field(offset: usize) -> u32 {
    offset as u32
}

pub(crate) const TABLE: u32 = field(offset_of!(Runtime, table));
pub(crate) const TIMESTAMP: u32 = field(offset_of!(Runtime, timestamp));
#[cfg(test)]
pub(crate) const CHANNEL_BATCHES: u32 = field(offset_of!(Runtime, channel_batches));
#[cfg(test)]
pub(crate) const NATIVE_BATCHES: u32 = field(offset_of!(Runtime, native_batches));
pub(crate) const CLASSES: u32 = field(offset_of!(Runtime, classes));
pub(crate) const BODY: u32 = field(offset_of!(Runtime, body));
pub(crate) const BODY_VALUE: u32 = field(offset_of!(Runtime, body_value));
pub(crate) const BODY_CLASSES: u32 =
    BODY + offset_of!(adv_cpu_core::body::BodyContext, classes) as u32;
pub(crate) const BODY_STACK: u32 = field(offset_of!(Runtime, body_stack));
pub(crate) const SPIN_YIELD: u32 = field(offset_of!(Runtime, spin_yield));
pub(crate) const RECALL: u32 = field(offset_of!(Runtime, recall));
pub(crate) const RECALL_MASK: u32 = field(offset_of!(Runtime, recall_mask));
pub(crate) const COMPUTATION_PENDING: u32 = field(offset_of!(Runtime, computation_pending));
pub(crate) const COMPUTATION_PENDING_MASK: u32 =
    field(offset_of!(Runtime, computation_pending_mask));
pub(crate) const COMPLETED: u32 = field(offset_of!(Runtime, completed));
pub(crate) const COMPLETED_LIMIT: u32 = field(offset_of!(Runtime, completed_limit));
pub(crate) const SCOPE_CELLS: usize = 8;
pub(crate) const SCOPE_FRAME: u32 = field(offset_of!(Runtime, scope_frame));
pub(crate) const SCOPE_GPR_WRITTEN: u32 = field(offset_of!(Runtime, scope_gpr_written));
pub(crate) const SCOPE_WRITTEN: u32 = field(offset_of!(Runtime, scope_written));
pub(crate) const ROW_WORK: u32 = field(offset_of!(Runtime, row_work));
pub(crate) const ROW_COUNT: u32 = field(offset_of!(Runtime, row_count));
#[cfg(native)]
pub(crate) const ROW_SUPPRESSED: u32 = field(offset_of!(Runtime, row_suppressed));
pub(crate) const HEAD_EXIT: u32 = field(offset_of!(Runtime, head_exit));
pub(crate) const RECOVERY_RECALLED: u32 = field(offset_of!(Runtime, recovery.recalled));
pub(crate) const RECOVERY_CELLS: u32 = field(offset_of!(Runtime, recovery.cells));
pub(crate) const RECOVERY_HEAD: u32 = field(offset_of!(Runtime, recovery.head));
pub(crate) const OFFER_GATE: u32 = field(offset_of!(Runtime, offer_gate));
pub(crate) const DEFERRED: u32 = field(offset_of!(Runtime, deferred));
pub(crate) const SLICE_RENEWED: u32 = field(offset_of!(Runtime, slice_renewed));
pub(crate) const RESIDENT_CHECKPOINT_EXIT: u32 =
    field(offset_of!(Runtime, resident_checkpoint_exit));
/// Inner checkpoints a recall waits through before it leaves where it is:
/// a few outer iterations of a hot computation.
pub(crate) use crate::policy::worker::{COMPUTATION_SLICE, RECALL_GRACE};
pub(crate) const ALIAS: u32 = field(offset_of!(Runtime, alias));
pub(crate) const ALIAS_CLASSES: u32 = field(offset_of!(Runtime, alias_classes));
pub(crate) const CODE_LINES: u32 = field(offset_of!(Runtime, code_lines));
pub(crate) const CPU_STATE: u32 = field(offset_of!(Runtime, cpu));
pub(crate) const EIP: u32 = field(offset_of!(CpuState, eip));
pub(crate) const CLOCK_READ: u32 = field(offset_of!(CpuState, clock_read));
pub(crate) const FS_BASE: u32 = field(offset_of!(CpuState, fs_base));
pub(crate) const XMM: u32 = field(offset_of!(CpuState, xmm));
pub(crate) const MMX: u32 = field(offset_of!(CpuState, mmx));
pub(crate) const X87_REGS: u32 = field(offset_of!(CpuState, x87.regs));
pub(crate) const X87_PAIRS: u32 = field(offset_of!(CpuState, x87_pairs.pairs));
pub(crate) const X87_PENDING: u32 = field(offset_of!(CpuState, x87_pairs.pending));
pub(crate) const X87_STATUS: u32 = field(offset_of!(CpuState, x87.status));
pub(crate) const X87_TAG: u32 = field(offset_of!(CpuState, x87.tag));
pub(crate) const X87_CONTROL: u32 = field(offset_of!(CpuState, x87.control));
pub(crate) const X87_OPCODE: u32 = field(offset_of!(CpuState, x87.opcode));
pub(crate) const X87_IP: u32 = field(offset_of!(CpuState, x87.ip));
pub(crate) const MMX_MODE: u32 = field(offset_of!(CpuState, mmx_mode));
pub(crate) const MXCSR: u32 = field(offset_of!(CpuState, mxcsr));
pub(crate) const EFLAGS: u32 = field(offset_of!(CpuState, eflags));
pub(crate) const SEGMENTS: u32 = field(offset_of!(CpuState, segments.selectors));

/// CF PF AF ZF SF DF OF: the flags the stubs map.
pub const MAPPED_FLAGS: u32 = 0xcd5;

#[cfg(native)]
pub(crate) const RECOVERY_VERSION: u32 = field(offset_of!(Runtime, recovery.version));
pub(crate) const PLAN_OBSERVATION: u32 = field(offset_of!(Runtime, plan_observation));

/// Byte offsets from a backward link's patch word.
pub(crate) const BACK_COUNT: usize = 20;
pub(crate) const SENSOR_BYTES: usize = 5 * 4;
pub(crate) const BACK_UNIT: usize = BACK_COUNT + SENSOR_BYTES;
pub(crate) const BACK_COUNTER: usize = BACK_UNIT + 4;
pub(crate) const BACK_END: usize = BACK_COUNTER + 8 + 16;

/// A64A-PLACE-3. Only scratch registers are live here. Neither the active
/// countdown nor its one-word replacement changes the guest NZCV image.
pub(crate) fn emit_sensor(
    asm: &mut Asm,
    counter: crate::asm::Label,
    address: Reg,
    value: Reg,
    trigger: crate::asm::Label,
) {
    asm.ldr_literal(address, counter);
    asm.emit_all(&[
        ldr(W, value, address, 0),
        sub_imm(W, value, value, 1, false),
        str(W, value, address, 0),
    ]);
    asm.cbz(W, false, value, trigger);
}

/// What a probe's `call` stub site does at its instruction (A64-CTL-16):
/// bit 62 marks the site and bits 60-61 hold these.
pub(crate) const PROBE_BEGIN: u8 = 1;
pub(crate) const PROBE_END: u8 = 2;

pub(crate) const VALUE_ACCESS_REFUSED: u32 = 1 << 9;
pub(crate) const VALUE_STORE_READY: u32 = 1 << 8;
pub(crate) const VALUE_UNSUPPORTED: u32 = 1 << 15;
pub(crate) const VALUE_ADDRESS: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, address));
pub(crate) const VALUE_OPERAND: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, operand));
pub(crate) const VALUE_XMM: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, xmm));
pub(crate) const VALUE_MMX: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, mmx));
pub(crate) const VALUE_REGS: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, regs));
pub(crate) const VALUE_EFLAGS: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, eflags));
pub(crate) const VALUE_MXCSR: u32 = VALUE_FRAME + field(offset_of!(ValueFrame, mxcsr));
const VALUE_FRAME: u32 = field(offset_of!(Runtime, value_frame));

const FP_COUNTERS: u32 = field(offset_of!(Runtime, fp));
pub(crate) const FP_FPCR_WRITES: u32 = FP_COUNTERS + field(offset_of!(FpCounters, fpcr_writes));
pub(crate) const FP_FPSR_READS: u32 = FP_COUNTERS + field(offset_of!(FpCounters, fpsr_reads));
pub(crate) const FP_FPSR_FOLDS: u32 = FP_COUNTERS + field(offset_of!(FpCounters, fpsr_folds));
pub(crate) const FP_FPSR_ISOLATIONS: u32 =
    FP_COUNTERS + field(offset_of!(FpCounters, fpsr_isolations));
pub(crate) const FP_FAST_COMPLETIONS: u32 =
    FP_COUNTERS + field(offset_of!(FpCounters, fast_completions));
pub(crate) const FP_VECTOR_STRIPS: u32 = FP_COUNTERS + field(offset_of!(FpCounters, vector_strips));
pub(crate) const FP_STRIP_BAILS: u32 = FP_COUNTERS + field(offset_of!(FpCounters, strip_bails));
pub(crate) const FP_STRIP_REPLAYS: u32 = FP_COUNTERS + field(offset_of!(FpCounters, strip_replays));

/// `Runtime::fpsr_owner`: hardware FPSR holds no uncommitted guest sticky bits.
pub(crate) const FPSR_CLEAN: u8 = 0;
/// `Runtime::fpsr_owner`: hardware FPSR accumulates lazy SSE sticky bits (A64F-FP-5).
pub(crate) const FPSR_SSE_LIVE: u8 = 1;
pub(crate) const HOST_FPCR: u32 = field(offset_of!(Runtime, host_fpcr));
pub(crate) const ACTIVE_FPCR: u32 = field(offset_of!(Runtime, active_fpcr));
pub(crate) const FPSR_OWNER: u32 = field(offset_of!(Runtime, fpsr_owner));

/// Increments a 64-bit counter in `Runtime::fp` by a small constant without
/// clobbering guest NZCV flags.
pub(crate) fn emit_inc_fp_counter(asm: &mut Asm, offset: u32, delta: u32, scratch: Reg) {
    use crate::encode::Size::X;
    let rt = Reg::new(29);
    asm.emit_all(&[
        ldr(X, scratch, rt, offset),
        add_imm(X, scratch, scratch, delta, false),
        str(X, scratch, rt, offset),
    ]);
}

/// Adds a 64-bit register `amount` to a counter in `Runtime::fp` without
/// clobbering guest NZCV flags.
pub(crate) fn emit_add_fp_counter(asm: &mut Asm, offset: u32, amount: Reg, scratch: Reg) {
    use crate::encode::Size::X;
    let rt = Reg::new(29);
    asm.emit_all(&[
        ldr(X, scratch, rt, offset),
        add(X, scratch, scratch, amount, Shift::Lsl, 0),
        str(X, scratch, rt, offset),
    ]);
}

/// Host base of the alias data view relative to guest address zero.
#[cfg(native)]
pub(crate) fn alias_base(memory: &Memory) -> u64 {
    (memory.ptr.as_ptr() as usize).wrapping_sub(memory.base as usize) as u64
}

/// Publish the source and kind saved in the generated branch payload.
#[cfg(native)]
pub(crate) fn record_branch(cpu: &mut CpuState, branch: u64, target: u32) {
    if branch != 0 {
        cpu.last_indirect_branch = IndirectBranch {
            source: branch as u32,
            target,
            kind: match branch >> 32 {
                1 => IndirectBranchKind::Call,
                2 => IndirectBranchKind::Jump,
                _ => IndirectBranchKind::Return,
            },
        };
    }
}
