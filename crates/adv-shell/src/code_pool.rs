//! iOS executable code-pool telemetry and error classification (IOS-JIT-1, IOS-JIT-2).
//!
//! Reports only observed allocator state and outcome. Sizing and headroom fields
//! match `adv-cpu-a64::CodePoolSnapshot` directly so hookup to
//! `adv_runtime::code_pool_snapshot()` requires no translation layer, and pre-attach
//! size estimates are never fabricated.

use std::fmt;

/// Authoritative sizing and headroom snapshot matching `adv-cpu-a64::CodePoolSnapshot`,
/// captured by the AArch64 code-pool allocator at actual preparation time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodePoolSnapshot {
    /// Prepared executable pool size in bytes (`None` if allocation failed before mapping).
    pub prepared_bytes: Option<usize>,
    /// Explicit `ADV_A64_CODE_POOL_MIB` override observed by the allocator, when set.
    pub requested_mib: Option<usize>,
    /// Virtual-address-derived size ceiling in bytes observed by the allocator.
    pub va_cap_bytes: usize,
    /// TXM physical-memory-derived size ceiling in bytes (`None` when TXM does not apply).
    pub txm_cap_bytes: Option<usize>,
    /// Available Jetsam process memory in bytes observed by the allocator at preparation time.
    pub available_memory_bytes: Option<u64>,
    /// Whether the process held the jumbo virtual address map at preparation time.
    pub jumbo_va: bool,
    /// Whether TXM upfront page preparation applied.
    pub txm_mode: bool,
    /// Allocation or preparation error recorded by the allocator, when failed.
    pub error: Option<String>,
}

impl CodePoolSnapshot {
    /// Builds a snapshot directly from the allocator's captured fields in the
    /// exact layout of `adv_runtime::CodePoolSnapshot`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        prepared_bytes: Option<usize>,
        requested_mib: Option<usize>,
        va_cap_bytes: usize,
        txm_cap_bytes: Option<usize>,
        available_memory_bytes: Option<u64>,
        jumbo_va: bool,
        txm_mode: bool,
        error: Option<String>,
    ) -> Self {
        Self {
            prepared_bytes,
            requested_mib,
            va_cap_bytes,
            txm_cap_bytes,
            available_memory_bytes,
            jumbo_va,
            txm_mode,
            error,
        }
    }

    /// Prepared executable pool size in MiB, when mapped.
    pub const fn prepared_mib(&self) -> Option<usize> {
        match self.prepared_bytes {
            Some(bytes) => Some(bytes >> 20),
            None => None,
        }
    }

    /// Virtual-address-derived pool size ceiling in MiB.
    pub const fn va_cap_mib(&self) -> usize {
        self.va_cap_bytes >> 20
    }

    /// TXM physical-memory-derived pool size ceiling in MiB, when TXM applies.
    pub const fn txm_cap_mib(&self) -> Option<usize> {
        match self.txm_cap_bytes {
            Some(bytes) => Some(bytes >> 20),
            None => None,
        }
    }

    /// Effective adaptive pool size ceiling in MiB (`min(va_cap_mib, txm_cap_mib)`).
    pub const fn adaptive_cap_mib(&self) -> usize {
        let va = self.va_cap_mib();
        match self.txm_cap_mib() {
            Some(txm) if txm < va => txm,
            _ => va,
        }
    }

    /// Available Jetsam process memory in MiB, when observed by the allocator.
    pub const fn available_memory_mib(&self) -> Option<u64> {
        match self.available_memory_bytes {
            Some(bytes) => Some(bytes >> 20),
            None => None,
        }
    }
}

#[cfg(target_os = "ios")]
impl From<adv_runtime::CodePoolSnapshot> for CodePoolSnapshot {
    fn from(raw: adv_runtime::CodePoolSnapshot) -> Self {
        Self::from_parts(
            raw.prepared_bytes,
            raw.requested_mib,
            raw.va_cap_bytes,
            raw.txm_cap_bytes,
            raw.available_memory_bytes,
            raw.jumbo_va,
            raw.txm_mode,
            raw.error,
        )
    }
}

/// Observed lifecycle state of the process-wide iOS executable code pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodePoolStatus {
    /// No preparation attempt has completed yet.
    Pending,
    /// Executable pool is prepared and ready for translated native code.
    Ready,
    /// Preparation failed; guests run on Tier 0.
    Failed,
}

impl CodePoolStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }
}

/// Structured classification for iOS adaptive pool and pipelined debugger helper failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodePoolFailure {
    /// Virtual address or TXM Jetsam headroom could not satisfy any pool tier or override.
    InsufficientHeadroom,
    /// `ADV_A64_CODE_POOL_MIB` could not be parsed or overflowed.
    InvalidOverride,
    /// Pipelined gdb-remote helper hit its work, drain, or cleanup deadline.
    HelperTimeout,
    /// Debugger detach failed or pipelined replies remained outstanding at detach.
    DebuggerDetach,
    /// Debugger failed to allocate, touch, or alias executable code pages.
    PagePrepareFailed,
    /// No debugger was attached when pool preparation ran.
    DebuggerNotAttached,
    /// iOS 26+ requires StikDebug's universal script for TXM preparation.
    UniversalScriptRequired,
    /// Any other preparation or helper failure.
    Other,
}

impl CodePoolFailure {
    /// Classifies an error string emitted by `adv-cpu-a64` or `adv-jit-helper`.
    pub fn classify(error: &str) -> Self {
        let lower = error.to_ascii_lowercase();
        if lower.contains("insufficient headroom") {
            Self::InsufficientHeadroom
        } else if lower.contains("invalid adv_a64_code_pool_mib")
            || lower.contains("code pool size overflow")
        {
            Self::InvalidOverride
        } else if lower.contains("debugger replies outstanding at detach")
            || lower.contains("debugger detach failed")
        {
            Self::DebuggerDetach
        } else if lower.contains("timed out") || lower.contains("deadline has elapsed") {
            Self::HelperTimeout
        } else if lower.contains("universal.js") {
            Self::UniversalScriptRequired
        } else if lower.contains("no debugger is attached") || lower.contains("did not attach") {
            Self::DebuggerNotAttached
        } else if lower.contains("prepare a code page")
            || lower.contains("jit allocation failed")
            || lower.contains("did not prepare an executable region")
            || lower.contains("alias code region")
        {
            Self::PagePrepareFailed
        } else {
            Self::Other
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InsufficientHeadroom => "insufficient_headroom",
            Self::InvalidOverride => "invalid_override",
            Self::HelperTimeout => "helper_timeout",
            Self::DebuggerDetach => "debugger_detach",
            Self::PagePrepareFailed => "page_prepare_failed",
            Self::DebuggerNotAttached => "debugger_not_attached",
            Self::UniversalScriptRequired => "universal_script_required",
            Self::Other => "other",
        }
    }
}

/// Reconciles concurrent `adv-jit-helper` and in-process pool preparation outcomes.
///
/// When both fail, keeps pool sizing rejections (`InsufficientHeadroom` /
/// `InvalidOverride`) over downstream helper errors, and otherwise surfaces the
/// pipelined helper's timeout, detach, or page-write error over generic
/// in-process preparation failures.
pub fn merge_helper_and_pool_errors(
    helper: Result<(), String>,
    pool: Result<(), String>,
) -> Result<(), String> {
    match (helper, pool) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(pool_err)) => Err(pool_err),
        (Err(helper_err), Ok(())) => Err(helper_err),
        (Err(helper_err), Err(pool_err)) => match CodePoolFailure::classify(&pool_err) {
            CodePoolFailure::InsufficientHeadroom | CodePoolFailure::InvalidOverride => {
                Err(pool_err)
            }
            _ => Err(helper_err),
        },
    }
}

/// Observed state of the iOS executable code pool.
///
/// Sizing fields are populated only when backed by an authoritative
/// [`CodePoolSnapshot`] captured by the allocator at preparation time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodePoolTelemetry {
    pub status: CodePoolStatus,
    /// Prepared pool size in MiB when `status == CodePoolStatus::Ready` and an
    /// authoritative allocator snapshot is available.
    pub prepared_mib: Option<usize>,
    /// Authoritative sizing and headroom snapshot from the allocator, when available.
    pub snapshot: Option<CodePoolSnapshot>,
    /// Structured failure classification when preparation failed.
    pub failure_kind: Option<CodePoolFailure>,
    /// Raw pool preparation error when `status == CodePoolStatus::Failed`.
    pub error: Option<String>,
}

impl CodePoolTelemetry {
    /// Builds telemetry strictly from observed allocator state and an optional
    /// authoritative allocator snapshot.
    ///
    /// While `state` is `None` (pending), any snapshot is withheld so callers
    /// never observe pre-attach sizing guesses.
    pub fn from_observed(
        state: Option<Result<(), String>>,
        snapshot: Option<CodePoolSnapshot>,
    ) -> Self {
        match state {
            None => Self {
                status: CodePoolStatus::Pending,
                prepared_mib: None,
                snapshot: None,
                failure_kind: None,
                error: None,
            },
            Some(Ok(())) => {
                let prepared_mib = snapshot
                    .as_ref()
                    .and_then(|s| s.prepared_bytes.map(|b| b >> 20));
                Self {
                    status: CodePoolStatus::Ready,
                    prepared_mib,
                    snapshot,
                    failure_kind: None,
                    error: None,
                }
            }
            Some(Err(err)) => {
                let failure_kind = Some(CodePoolFailure::classify(&err));
                Self {
                    status: CodePoolStatus::Failed,
                    prepared_mib: None,
                    snapshot,
                    failure_kind,
                    error: Some(err),
                }
            }
        }
    }

    /// Builds telemetry from observed allocator state and any snapshot type
    /// convertible via `Into<CodePoolSnapshot>` (such as `adv_runtime::CodePoolSnapshot`).
    pub fn from_observed_into<S: Into<CodePoolSnapshot>>(
        state: Option<Result<(), String>>,
        snapshot: Option<S>,
    ) -> Self {
        Self::from_observed(state, snapshot.map(Into::into))
    }

    /// iOS: builds telemetry directly from the live `adv_runtime::code_pool_state()`
    /// and `adv_runtime::code_pool_snapshot()` allocator observation.
    #[cfg(target_os = "ios")]
    pub fn from_runtime_snapshot() -> Self {
        Self::from_observed_into(
            adv_runtime::code_pool_state(),
            adv_runtime::code_pool_snapshot(),
        )
    }

    /// Virtual-address-derived size ceiling in MiB, when a snapshot is present.
    pub fn va_cap_mib(&self) -> Option<usize> {
        self.snapshot.as_ref().map(|s| s.va_cap_bytes >> 20)
    }

    /// TXM physical-memory-derived size ceiling in MiB, when TXM applied.
    pub fn txm_cap_mib(&self) -> Option<usize> {
        self.snapshot
            .as_ref()
            .and_then(|s| s.txm_cap_bytes.map(|b| b >> 20))
    }

    /// Effective adaptive size ceiling in MiB (`min(va_cap_mib, txm_cap_mib)`).
    pub fn adaptive_cap_mib(&self) -> Option<usize> {
        let va = self.va_cap_mib()?;
        Some(match self.txm_cap_mib() {
            Some(txm) if txm < va => txm,
            _ => va,
        })
    }

    /// Available Jetsam process memory in MiB observed at preparation time.
    pub fn available_memory_mib(&self) -> Option<u64> {
        self.snapshot
            .as_ref()
            .and_then(|s| s.available_memory_bytes.map(|b| b >> 20))
    }

    /// Whether the process held the jumbo virtual address map at preparation time.
    pub fn jumbo_va(&self) -> Option<bool> {
        self.snapshot.as_ref().map(|s| s.jumbo_va)
    }

    /// Whether TXM upfront page preparation applied.
    pub fn txm_mode(&self) -> Option<bool> {
        self.snapshot.as_ref().map(|s| s.txm_mode)
    }

    /// Explicit `ADV_A64_CODE_POOL_MIB` override observed by the allocator.
    pub fn requested_mib(&self) -> Option<usize> {
        self.snapshot.as_ref().and_then(|s| s.requested_mib)
    }
}

impl From<CodePoolSnapshot> for CodePoolTelemetry {
    fn from(snapshot: CodePoolSnapshot) -> Self {
        let state = match (&snapshot.error, snapshot.prepared_bytes) {
            (Some(err), _) => Some(Err(err.clone())),
            (None, Some(_)) => Some(Ok(())),
            (None, None) => None,
        };
        Self::from_observed(state, Some(snapshot))
    }
}

impl From<Option<CodePoolSnapshot>> for CodePoolTelemetry {
    fn from(snapshot: Option<CodePoolSnapshot>) -> Self {
        match snapshot {
            Some(snapshot) => Self::from(snapshot),
            None => Self::from_observed(None, None),
        }
    }
}

impl fmt::Display for CodePoolTelemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.status.as_str())?;
        if let Some(mib) = self.prepared_mib {
            write!(f, " {mib} MiB")?;
        }
        if let Some(kind) = self.failure_kind {
            write!(f, " [{}]", kind.as_str())?;
        }
        if let (Some(cap), Some(va_cap), Some(jumbo_va), Some(txm_mode)) = (
            self.adaptive_cap_mib(),
            self.va_cap_mib(),
            self.jumbo_va(),
            self.txm_mode(),
        ) {
            write!(f, " (cap={cap} MiB, va_cap={va_cap} MiB")?;
            if let Some(txm_cap) = self.txm_cap_mib() {
                write!(f, ", txm_cap={txm_cap} MiB")?;
            }
            if let Some(avail_mem) = self.available_memory_mib() {
                write!(f, ", avail_mem={avail_mem} MiB")?;
            }
            write!(f, ", jumbo_va={jumbo_va}, txm_mode={txm_mode}")?;
            if let Some(req) = self.requested_mib() {
                write!(f, ", requested={req} MiB")?;
            }
            f.write_str(")")?;
        }
        Ok(())
    }
}

/// iOS: observed allocator code-pool snapshot from `adv-runtime`, when prepared.
#[cfg(target_os = "ios")]
pub fn code_pool_snapshot() -> Option<CodePoolSnapshot> {
    adv_runtime::code_pool_snapshot().map(CodePoolSnapshot::from)
}

/// iOS: observed code-pool telemetry from `adv-runtime`, backed directly by
/// `adv_runtime::code_pool_state()` and `adv_runtime::code_pool_snapshot()`.
#[cfg(target_os = "ios")]
pub fn code_pool_telemetry() -> CodePoolTelemetry {
    CodePoolTelemetry::from_runtime_snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: IOS-JIT-1, IOS-JIT-2
    #[test]
    fn classifies_adaptive_pool_and_pipelined_helper_failures() {
        let cases = [
            (
                "insufficient headroom for the iOS code pool",
                CodePoolFailure::InsufficientHeadroom,
            ),
            (
                "invalid ADV_A64_CODE_POOL_MIB",
                CodePoolFailure::InvalidOverride,
            ),
            (
                "JIT helper timed out (preparing)",
                CodePoolFailure::HelperTimeout,
            ),
            (
                "deadline has elapsed (preparing)",
                CodePoolFailure::HelperTimeout,
            ),
            (
                "debugger replies outstanding at detach (preparing)",
                CodePoolFailure::DebuggerDetach,
            ),
            (
                "debugger detach failed (preparing)",
                CodePoolFailure::DebuggerDetach,
            ),
            (
                "debugger could not prepare a code page: E01 (preparing)",
                CodePoolFailure::PagePrepareFailed,
            ),
            (
                "JIT allocation failed: E0c (preparing)",
                CodePoolFailure::PagePrepareFailed,
            ),
            (
                "the debugger did not prepare an executable region",
                CodePoolFailure::PagePrepareFailed,
            ),
            (
                "JIT unavailable: no debugger is attached (launch through StikDebug)",
                CodePoolFailure::DebuggerNotAttached,
            ),
            (
                "JIT unavailable: iOS 26 needs StikDebug's universal.js script for Hitode",
                CodePoolFailure::UniversalScriptRequired,
            ),
            ("unexpected transport error", CodePoolFailure::Other),
        ];
        for (message, expected) in cases {
            assert_eq!(CodePoolFailure::classify(message), expected, "{message}");
        }
    }

    // spec: IOS-JIT-1, IOS-JIT-2
    #[test]
    fn telemetry_reports_only_observed_state_and_authoritative_snapshots() {
        let snapshot = CodePoolSnapshot {
            prepared_bytes: Some(384 << 20),
            requested_mib: None,
            va_cap_bytes: 1024 << 20,
            txm_cap_bytes: Some(384 << 20),
            available_memory_bytes: Some(1536 << 20),
            jumbo_va: true,
            txm_mode: true,
            error: None,
        };
        assert_eq!(snapshot.prepared_mib(), Some(384));
        assert_eq!(snapshot.va_cap_mib(), 1024);
        assert_eq!(snapshot.txm_cap_mib(), Some(384));
        assert_eq!(snapshot.adaptive_cap_mib(), 384);
        assert_eq!(snapshot.available_memory_mib(), Some(1536));

        // Pending never reports sizing even if a snapshot were somehow passed.
        let pending = CodePoolTelemetry::from_observed(None, Some(snapshot.clone()));
        assert_eq!(pending.status, CodePoolStatus::Pending);
        assert_eq!(pending.prepared_mib, None);
        assert_eq!(pending.snapshot, None);
        assert_eq!(pending.to_string(), "pending");

        // Ready without an allocator snapshot omits fabricated sizes cleanly.
        let ready_observed_only = CodePoolTelemetry::from_observed(Some(Ok(())), None);
        assert_eq!(ready_observed_only.status, CodePoolStatus::Ready);
        assert_eq!(ready_observed_only.prepared_mib, None);
        assert_eq!(ready_observed_only.snapshot, None);
        assert_eq!(ready_observed_only.to_string(), "ready");

        // Ready with an authoritative allocator snapshot surfaces exact prepared MiB and caps.
        let ready = CodePoolTelemetry::from_observed(Some(Ok(())), Some(snapshot));
        assert_eq!(ready.status, CodePoolStatus::Ready);
        assert_eq!(ready.prepared_mib, Some(384));
        assert_eq!(ready.adaptive_cap_mib(), Some(384));
        assert_eq!(ready.va_cap_mib(), Some(1024));
        assert_eq!(ready.txm_cap_mib(), Some(384));
        assert_eq!(ready.available_memory_mib(), Some(1536));
        assert_eq!(ready.jumbo_va(), Some(true));
        assert_eq!(ready.txm_mode(), Some(true));
        assert_eq!(ready.requested_mib(), None);
        assert_eq!(ready.failure_kind, None);
        let text = ready.to_string();
        assert!(text.contains("ready 384 MiB"), "{text}");
        assert!(text.contains("cap=384 MiB"), "{text}");
        assert!(text.contains("txm_cap=384 MiB"), "{text}");
        assert!(text.contains("avail_mem=1536 MiB"), "{text}");
        assert!(text.contains("jumbo_va=true"), "{text}");
        assert!(text.contains("txm_mode=true"), "{text}");

        // Pre-TXM snapshot with unavailable memory cap/headroom omits TXM fields cleanly.
        let non_txm_snapshot = CodePoolSnapshot {
            prepared_bytes: Some(256 << 20),
            requested_mib: Some(256),
            va_cap_bytes: 512 << 20,
            txm_cap_bytes: None,
            available_memory_bytes: None,
            jumbo_va: false,
            txm_mode: false,
            error: None,
        };
        let non_txm = CodePoolTelemetry::from_observed(Some(Ok(())), Some(non_txm_snapshot));
        assert_eq!(non_txm.adaptive_cap_mib(), Some(512));
        assert_eq!(non_txm.txm_cap_mib(), None);
        assert_eq!(non_txm.available_memory_mib(), None);
        assert_eq!(non_txm.requested_mib(), Some(256));
        let non_txm_text = non_txm.to_string();
        assert!(non_txm_text.contains("ready 256 MiB"), "{non_txm_text}");
        assert!(
            non_txm_text.contains("cap=512 MiB, va_cap=512 MiB"),
            "{non_txm_text}"
        );
        assert!(!non_txm_text.contains("txm_cap="), "{non_txm_text}");
        assert!(!non_txm_text.contains("avail_mem="), "{non_txm_text}");
        assert!(non_txm_text.contains("requested=256 MiB"), "{non_txm_text}");

        let failed_snapshot = CodePoolSnapshot {
            prepared_bytes: None,
            requested_mib: None,
            va_cap_bytes: 1024 << 20,
            txm_cap_bytes: Some(88 << 20),
            available_memory_bytes: Some(600 << 20),
            jumbo_va: true,
            txm_mode: true,
            error: Some("insufficient headroom for the iOS code pool".into()),
        };
        let failed = CodePoolTelemetry::from_observed(
            Some(Err("insufficient headroom for the iOS code pool".into())),
            Some(failed_snapshot),
        );
        assert_eq!(failed.status, CodePoolStatus::Failed);
        assert_eq!(failed.prepared_mib, None);
        assert_eq!(
            failed.failure_kind,
            Some(CodePoolFailure::InsufficientHeadroom)
        );
        assert!(failed.to_string().contains("[insufficient_headroom]"));

        // Pool headroom rejection wins over a downstream helper failure.
        assert_eq!(
            merge_helper_and_pool_errors(
                Err("debugger detach failed (preparing)".into()),
                Err("insufficient headroom for the iOS code pool".into()),
            ),
            Err("insufficient headroom for the iOS code pool".into())
        );
        // Pipelined helper timeout/detach wins over generic pool wait failure.
        assert_eq!(
            merge_helper_and_pool_errors(
                Err("JIT helper timed out (preparing)".into()),
                Err("the debugger did not prepare an executable region".into()),
            ),
            Err("JIT helper timed out (preparing)".into())
        );
        assert_eq!(merge_helper_and_pool_errors(Ok(()), Ok(())), Ok(()));
    }

    // spec: IOS-JIT-1, IOS-JIT-2
    #[test]
    fn snapshot_from_helpers_convert_ready_failed_and_pending_states_cleanly() {
        struct RuntimeSnapshotStub {
            prepared_bytes: Option<usize>,
            requested_mib: Option<usize>,
            va_cap_bytes: usize,
            txm_cap_bytes: Option<usize>,
            available_memory_bytes: Option<u64>,
            jumbo_va: bool,
            txm_mode: bool,
            error: Option<String>,
        }

        impl From<RuntimeSnapshotStub> for CodePoolSnapshot {
            fn from(raw: RuntimeSnapshotStub) -> Self {
                Self::from_parts(
                    raw.prepared_bytes,
                    raw.requested_mib,
                    raw.va_cap_bytes,
                    raw.txm_cap_bytes,
                    raw.available_memory_bytes,
                    raw.jumbo_va,
                    raw.txm_mode,
                    raw.error,
                )
            }
        }

        let ready_stub = RuntimeSnapshotStub {
            prepared_bytes: Some(256 << 20),
            requested_mib: None,
            va_cap_bytes: 512 << 20,
            txm_cap_bytes: Some(256 << 20),
            available_memory_bytes: Some(1024 << 20),
            jumbo_va: true,
            txm_mode: true,
            error: None,
        };
        let from_into = CodePoolTelemetry::from_observed_into(Some(Ok(())), Some(ready_stub));
        assert_eq!(from_into.status, CodePoolStatus::Ready);
        assert_eq!(from_into.prepared_mib, Some(256));
        assert_eq!(from_into.adaptive_cap_mib(), Some(256));

        let direct_ready = CodePoolTelemetry::from(from_into.snapshot.clone().unwrap());
        assert_eq!(direct_ready, from_into);

        let failed_snap = CodePoolSnapshot::from_parts(
            None,
            Some(512),
            512 << 20,
            Some(128 << 20),
            Some(768 << 20),
            true,
            true,
            Some("insufficient headroom for the iOS code pool".into()),
        );
        let direct_failed = CodePoolTelemetry::from(Some(failed_snap));
        assert_eq!(direct_failed.status, CodePoolStatus::Failed);
        assert_eq!(direct_failed.prepared_mib, None);
        assert_eq!(
            direct_failed.failure_kind,
            Some(CodePoolFailure::InsufficientHeadroom)
        );
        assert_eq!(direct_failed.requested_mib(), Some(512));

        let pending_none = CodePoolTelemetry::from(None);
        assert_eq!(pending_none.status, CodePoolStatus::Pending);
        assert_eq!(pending_none.snapshot, None);

        let incomplete_snap =
            CodePoolSnapshot::from_parts(None, None, 128 << 20, None, None, false, false, None);
        let pending_incomplete = CodePoolTelemetry::from(incomplete_snap);
        assert_eq!(pending_incomplete.status, CodePoolStatus::Pending);
        assert_eq!(pending_incomplete.snapshot, None);
    }

    // spec: IOS-JIT-1, IOS-JIT-2
    #[cfg(target_os = "ios")]
    #[test]
    fn converts_live_runtime_code_pool_snapshot_directly() {
        let runtime_snap = adv_runtime::CodePoolSnapshot {
            prepared_bytes: Some(256 << 20),
            requested_mib: Some(256),
            va_cap_bytes: 512 << 20,
            txm_cap_bytes: Some(384 << 20),
            available_memory_bytes: Some(1536 << 20),
            jumbo_va: true,
            txm_mode: true,
            error: None,
        };
        let converted = CodePoolSnapshot::from(runtime_snap);
        assert_eq!(converted.prepared_mib(), Some(256));
        assert_eq!(converted.requested_mib, Some(256));
        assert_eq!(converted.va_cap_mib(), 512);
        assert_eq!(converted.txm_cap_mib(), Some(384));
        assert_eq!(converted.adaptive_cap_mib(), 384);
        assert_eq!(converted.available_memory_mib(), Some(1536));
        assert!(converted.jumbo_va);
        assert!(converted.txm_mode);
        assert_eq!(converted.error, None);

        let telemetry = CodePoolTelemetry::from_runtime_snapshot();
        assert_eq!(telemetry, code_pool_telemetry());
    }
}
