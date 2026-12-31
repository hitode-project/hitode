//! Stubs return a reviewed or return-type-derived failure. No fabricated success or output objects.
use crate::{ExportClass, Registry, personality, signature, trace};
use adv_machine::{Env, Outcome, ServiceEnv, layout::teb};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RunMode {
    #[default]
    Strict,
    Discovery,
}

#[derive(Debug, Clone)]
pub struct StubCall {
    pub module: String,
    pub name: String,
    pub caller: u32,
    pub context: u32,
    pub arguments: Vec<String>,
    pub failure_value: Option<u32>,
}

/// A failed feature probe is an observation, not proof that the export was required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicLookupKind {
    Unimplemented,
    MissingExport,
    InvalidModule,
    InitializationFailed,
    ResolutionFailed,
}

impl DynamicLookupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unimplemented => "unimplemented",
            Self::MissingExport => "missing_export",
            Self::InvalidModule => "invalid_module",
            Self::InitializationFailed => "initialization_failed",
            Self::ResolutionFailed => "resolution_failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicLookupFailure {
    pub sequence: u64,
    /// Requested DLL/export; a forwarded failure can have a different target.
    pub module: String,
    pub name: String,
    pub failure_module: Option<String>,
    pub failure_name: Option<String>,
    pub caller: u32,
    pub context: u32,
    pub kind: DynamicLookupKind,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageBoxCall {
    pub sequence: u64,
    /// Presentation serial at the call, to distinguish later recovered progress.
    pub frame: u32,
    pub api: String,
    pub caller: u32,
    pub context: u32,
    pub caption: String,
    pub text: String,
    pub style: u32,
    pub result: u32,
    /// Chronological evidence only: optional probes can precede unrelated messages.
    pub preceding_lookup_failure: Option<DynamicLookupFailure>,
}

/// Bounded font substitution and charset observations recorded on the slow path.
#[derive(Debug, Default, Clone)]
pub struct FontDiagnostics {
    pub missing_faces: BTreeSet<String>,
    pub substitutions: u32,
    pub charsets: BTreeSet<u8>,
    pub gdi_codepages: BTreeSet<u32>,
}

impl FontDiagnostics {
    pub fn record_substitution(&mut self, face: Option<&str>) {
        self.substitutions = self.substitutions.saturating_add(1);
        if let Some(face) = face
            && !face.is_empty()
            && self.missing_faces.len() < 32
        {
            self.missing_faces.insert(face.chars().take(64).collect());
        }
    }

    pub fn record_charset(&mut self, charset: u8) {
        if self.charsets.len() < 16 {
            self.charsets.insert(charset);
        }
    }

    pub fn record_gdi_codepage(&mut self, codepage: u32) {
        if self.gdi_codepages.len() < 8 {
            self.gdi_codepages.insert(codepage);
        }
    }
}

#[derive(Debug, Default)]
pub struct ApiDiagnostics {
    pub gaps: BTreeMap<String, u64>,
    pub recent_stubs: VecDeque<StubCall>,
    pub stub_calls: u64,
    /// Observed personality contract violations, independent of optional probes.
    pub structural_mismatches: u64,
    /// Explicit capability failures, not ordinary API errors such as missing files.
    pub warnings: BTreeMap<(String, String), u64>,
    pub unrecorded_warnings: u64,
    /// Bounded capability-probe rejections (e.g. D3D9 CheckDeviceFormat -> NOTAVAILABLE).
    pub probe_rejections: BTreeMap<(String, String), u64>,
    /// Bounded font substitution and charset observations.
    pub font_events: FontDiagnostics,
    pub dynamic_lookup_failures: VecDeque<DynamicLookupFailure>,
    pub dynamic_lookup_failure_count: u64,
    pub dropped_dynamic_lookup_failures: u64,
    pub message_boxes: VecDeque<MessageBoxCall>,
    pub message_box_count: u64,
    pub dropped_message_boxes: u64,
    pub truncated_diagnostic_fields: u64,
    /// Reviewed exports answered with their failure contract; not stub calls.
    pub reviewed_calls: BTreeMap<String, u64>,
    /// Discovery probes the personality rejected, keyed by `module!name`.
    pub rejected_probes: BTreeMap<String, RejectedProbe>,
    pub dropped_rejected_probes: u64,
    sequence: u64,
}

/// One rejected name; the class is None for a name the personality never declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectedProbe {
    pub class: Option<ExportClass>,
    pub count: u64,
    pub first_caller: u32,
}

fn bounded_text(text: String, characters: usize, truncated: &mut u64) -> String {
    if text.len() <= characters {
        text
    } else {
        let mut chars = text.chars();
        let bounded = chars.by_ref().take(characters).collect();
        if chars.next().is_some() {
            *truncated = truncated.saturating_add(1);
            bounded
        } else {
            text
        }
    }
}

/// Keep failures visible even when the caller ignores their return values.
/// This shares the existing per-machine diagnostics owner and bounds distinct
/// reasons; repeated glyphs or capability probes do not flood stderr.
pub fn warn_unavailable(env: &mut Env<'_>, api: &str, reason: &str) {
    if crate::capability::defer_warning(env, api, reason) {
        return;
    }
    let caller = env.caller();
    emit_warning(env, api, reason, caller, None);
}

/// Record a capability probe rejection (such as a rejected D3D9 format/usage
/// query) without treating it as an unimplemented stub.
pub fn record_probe_rejection(env: &mut Env<'_>, api: &str, detail: &str) {
    let diagnostics = env.ext.get_or_default::<ApiDiagnostics>();
    let key = (api.to_owned(), detail.to_owned());
    if let Some(count) = diagnostics.probe_rejections.get_mut(&key) {
        *count = count.saturating_add(1);
    } else if diagnostics.probe_rejections.len() < 32 {
        diagnostics.probe_rejections.insert(key, 1);
    }
}

/// Architecture-neutral [`warn_unavailable`] over [`ServiceEnv`].
pub fn warn_unavailable_service(env: &mut ServiceEnv<'_>, api: &str, reason: &str) {
    if crate::capability::defer_warning_ext(env.ext, env.context, api, reason) {
        return;
    }
    let diagnostics = env.ext.get_or_default::<ApiDiagnostics>();
    let key = (api.to_owned(), reason.to_owned());
    if let Some(count) = diagnostics.warnings.get_mut(&key) {
        *count = count.saturating_add(1);
    } else if diagnostics.warnings.len() < 64 {
        diagnostics.warnings.insert(key, 1);
        eprintln!("warning: {api}: {reason} (repetitions counted in report)");
    } else {
        diagnostics.unrecorded_warnings = diagnostics.unrecorded_warnings.saturating_add(1);
        if diagnostics.unrecorded_warnings == 1 {
            eprintln!(
                "warning: additional distinct compatibility warnings omitted; see report count"
            );
        }
    }
}

/// Architecture-neutral [`record_probe_rejection`] over [`ServiceEnv`].
pub fn record_probe_rejection_service(env: &mut ServiceEnv<'_>, api: &str, detail: &str) {
    let diagnostics = env.ext.get_or_default::<ApiDiagnostics>();
    let key = (api.to_owned(), detail.to_owned());
    if let Some(count) = diagnostics.probe_rejections.get_mut(&key) {
        *count = count.saturating_add(1);
    } else if diagnostics.probe_rejections.len() < 32 {
        diagnostics.probe_rejections.insert(key, 1);
    }
}

/// Architecture-neutral [`warn_structural`] over [`ServiceEnv`].
pub fn warn_structural_service(env: &mut ServiceEnv<'_>, api: &str, reason: &str) {
    let diagnostics = env.ext.get_or_default::<ApiDiagnostics>();
    diagnostics.structural_mismatches = diagnostics.structural_mismatches.saturating_add(1);
    warn_unavailable_service(env, api, reason);
}

/// Structural mismatches disqualify acceptance even if a host frontend returns
/// success. Ordinary optional capability warnings keep their existing policy.
pub fn warn_structural(env: &mut Env<'_>, api: &str, reason: &str) {
    let diagnostics = env.ext.get_or_default::<ApiDiagnostics>();
    diagnostics.structural_mismatches = diagnostics.structural_mismatches.saturating_add(1);
    warn_unavailable(env, api, reason);
}

pub(crate) fn emit_warning(
    env: &mut Env<'_>,
    api: &str,
    reason: &str,
    caller: u32,
    sample: Option<&str>,
) {
    let diagnostics = env.ext.get_or_default::<ApiDiagnostics>();
    let key = (api.to_owned(), reason.to_owned());
    if let Some(count) = diagnostics.warnings.get_mut(&key) {
        *count = count.saturating_add(1);
    } else if diagnostics.warnings.len() < 64 {
        diagnostics.warnings.insert(key, 1);
        eprintln!(
            "warning: {api}: {reason} (guest caller {caller:#010x}; repetitions counted in report)"
        );
        if let Some(sample) = sample {
            eprintln!("  first rejected call arguments: {sample}");
        }
        env.sys
            .trace
            .warning(env.context, env.sys.frame, caller, api, reason, sample);
    } else {
        diagnostics.unrecorded_warnings = diagnostics.unrecorded_warnings.saturating_add(1);
        if diagnostics.unrecorded_warnings == 1 {
            eprintln!(
                "warning: additional distinct compatibility warnings omitted; see report count"
            );
            env.sys.trace.warning(
                env.context,
                env.sys.frame,
                caller,
                api,
                "additional distinct compatibility warnings omitted; see report count",
                None,
            );
        }
    }
}

impl ApiDiagnostics {
    pub fn acceptance_eligible(&self, mode: RunMode) -> bool {
        mode == RunMode::Strict && self.stub_calls == 0 && self.structural_mismatches == 0
    }

    fn next_sequence(&mut self) -> u64 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    /// Record only failed dynamic lookups, without changing the API's result or
    /// making an optional probe into a called stub. Counters expose truncation.
    pub fn record_dynamic_lookup_failure(&mut self, mut failure: DynamicLookupFailure) {
        failure.sequence = self.next_sequence();
        let truncated = &mut self.truncated_diagnostic_fields;
        failure.module = bounded_text(failure.module, 256, truncated);
        failure.name = bounded_text(failure.name, 256, truncated);
        failure.failure_module = failure
            .failure_module
            .map(|name| bounded_text(name, 256, truncated));
        failure.failure_name = failure
            .failure_name
            .map(|name| bounded_text(name, 256, truncated));
        failure.reason = bounded_text(failure.reason, 1024, truncated);
        self.dynamic_lookup_failure_count = self.dynamic_lookup_failure_count.saturating_add(1);
        if self.dynamic_lookup_failures.len() == 64 {
            self.dynamic_lookup_failures.pop_front();
            self.dropped_dynamic_lookup_failures =
                self.dropped_dynamic_lookup_failures.saturating_add(1);
        }
        self.dynamic_lookup_failures.push_back(failure);
    }

    /// Capture the decoded message even if no host logger is installed. The
    /// same-thread preceding lookup remains available after later probes evict
    /// the lookup ring; consumers must independently establish any attribution.
    pub fn record_message_box(&mut self, mut message: MessageBoxCall) {
        message.sequence = self.next_sequence();
        let truncated = &mut self.truncated_diagnostic_fields;
        message.api = bounded_text(message.api, 256, truncated);
        message.caption = bounded_text(message.caption, 256, truncated);
        message.text = bounded_text(message.text, 4096, truncated);
        message.preceding_lookup_failure = self
            .dynamic_lookup_failures
            .iter()
            .rev()
            .find(|failure| failure.context == message.context)
            .cloned();
        self.message_box_count = self.message_box_count.saturating_add(1);
        if self.message_boxes.len() == 32 {
            self.message_boxes.pop_front();
            self.dropped_message_boxes = self.dropped_message_boxes.saturating_add(1);
        }
        self.message_boxes.push_back(message);
    }

    /// Guest-chosen names are unbounded, so distinct entries are capped.
    pub fn record_rejected_probe(&mut self, api: String, class: Option<ExportClass>, caller: u32) {
        if let Some(probe) = self.rejected_probes.get_mut(&api) {
            probe.count = probe.count.saturating_add(1);
        } else if self.rejected_probes.len() < 256 {
            let api = bounded_text(api, 256, &mut self.truncated_diagnostic_fields);
            self.rejected_probes.insert(
                api,
                RejectedProbe {
                    class,
                    count: 1,
                    first_caller: caller,
                },
            );
        } else {
            self.dropped_rejected_probes = self.dropped_rejected_probes.saturating_add(1);
        }
    }

    fn record(&mut self, call: StubCall) {
        *self
            .gaps
            .entry(format!("{}!{}", call.module, call.name))
            .or_default() += 1;
        self.stub_calls += 1;
        if self.recent_stubs.len() == 16 {
            self.recent_stubs.pop_front();
        }
        self.recent_stubs.push_back(call);
    }
}

pub fn failure_value(signature: &signature::Signature) -> Option<u32> {
    if signature.return_type == "Windows.Win32.Foundation.HRESULT" {
        return Some(0x8000_4001);
    }
    include_str!("../../../data/abi/failures.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .find_map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            if fields[0] == signature.module && fields[1] == signature.name {
                Some(u32::from_str_radix(fields[2], 16).expect("reviewed failure value"))
            } else {
                None
            }
        })
}

/// What a discovery stub returns: the registered failure, else the failure its
/// return type documents. Status types carry their not-implemented code, BOOL,
/// counts, handles and pointers are zero, and sentinel types use their invalid
/// value. Wide or floating returns have no derivable failure.
pub fn derived_failure(signature: &signature::Signature) -> Option<u32> {
    use signature::AbiKind;
    if let Some(value) = failure_value(signature) {
        return Some(value);
    }
    match signature.return_kind {
        AbiKind::Void | AbiKind::Pointer | AbiKind::Handle => return Some(0),
        AbiKind::AnsiString | AbiKind::WideString => return Some(0),
        AbiKind::U32 | AbiKind::I32 => {}
        _ => return None,
    }
    let module = |name: &str| signature.module.eq_ignore_ascii_case(name);
    Some(match signature.return_type {
        "HRESULT" => 0x8000_4001,
        "Windows.Win32.Foundation.NTSTATUS" => 0xc000_0002, // STATUS_NOT_IMPLEMENTED
        "Windows.Win32.Foundation.WIN32_ERROR" => 120,      // ERROR_CALL_NOT_IMPLEMENTED
        "Windows.Win32.Graphics.GdiPlus.Status" => 6,       // NotImplemented
        "errno_t" => 40,                                    // ENOSYS
        // INVALID_SOCKET, CLR_INVALID and WAIT_FAILED.
        "Windows.Win32.Networking.WinSock.SOCKET"
        | "Windows.Win32.Foundation.COLORREF"
        | "Windows.Win32.Foundation.WAIT_EVENT" => u32::MAX,
        // Untyped winmm results are MMRESULT codes, except device counts.
        _ if module("winmm.dll") && !signature.name.ends_with("GetNumDevs") => 8,
        // Untyped Winsock int results report failure as SOCKET_ERROR.
        "i32" if module("ws2_32.dll") || module("wsock32.dll") => u32::MAX,
        _ => 0,
    })
}

/// What a reviewed export returns: its registered failure, or nothing for a
/// void ABI. None means the review is incomplete and the export stays a stub.
pub fn reviewed_failure(signature: &signature::Signature) -> Option<u32> {
    if !personality::is_reviewed(signature.module, signature.name) || !signature.callable() {
        return None;
    }
    if signature.return_kind == signature::AbiKind::Void {
        return Some(0);
    }
    failure_value(signature)
}

fn return_failure(env: &mut Env<'_>, value: u32) -> Outcome {
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    let last_error = env.ctx().teb + teb::LAST_ERROR;
    if let Err(fault) =
        crate::GuestPtr::<u32>::new(last_error).write(env.cpu, ERROR_CALL_NOT_IMPLEMENTED)
    {
        return crate::guest::memory_failure(fault);
    }
    Outcome::Return(value)
}

pub(crate) fn dispatch(env: &mut Env<'_>) -> Outcome {
    let thunk = env.sys.thunks.get(env.thunk);
    let signature = &signature::signatures()[thunk.f.data as usize];
    if let Some(value) = reviewed_failure(signature) {
        // Discoverable on purpose, so the contract holds in every run mode;
        // diagnostics count it without changing what the title observes.
        let api = format!("{}!{}", signature.module, signature.name);
        *env.ext
            .get_or_default::<ApiDiagnostics>()
            .reviewed_calls
            .entry(api.clone())
            .or_default() += 1;
        warn_unavailable(
            env,
            &api,
            "reviewed export has no frontend; returning its registered failure",
        );
        return return_failure(env, value);
    }
    let mode = (env.sys.thunks.resolver() as &dyn Any)
        .downcast_ref::<Registry>()
        .expect("ABI registry resolved stub")
        .mode();
    let failure = derived_failure(signature);
    let call = StubCall {
        module: signature.module.to_owned(),
        name: signature.name.to_owned(),
        caller: env.caller(),
        context: env.context,
        arguments: trace::format_arguments(env.cpu, signature),
        failure_value: failure,
    };
    env.ext.get_or_default::<ApiDiagnostics>().record(call);
    warn_unavailable(
        env,
        &format!("{}!{}", signature.module, signature.name),
        "API has no implemented frontend; using a generated ABI failure stub",
    );
    if mode == RunMode::Strict {
        return Outcome::Fail(format!(
            "unimplemented: {}!{} (strict ABI stub)",
            signature.module, signature.name
        ));
    }
    if !signature.callable() {
        return Outcome::Fail(format!(
            "unimplemented: {}!{} (unsupported x86 ABI; discovery cannot return)",
            signature.module, signature.name
        ));
    }
    let Some(value) = failure else {
        return Outcome::Fail(format!(
            "unimplemented: {}!{} (return type has no derivable failure; discovery cannot return)",
            signature.module, signature.name
        ));
    };
    return_failure(env, value)
}

/// Existence metadata cannot authorize a return through an unknown ABI.
pub(crate) fn fixed_dispatch(env: &mut Env<'_>) -> Outcome {
    let thunk = env.sys.thunks.get(env.thunk);
    let module = thunk.module.clone();
    let name = thunk.name.clone();
    let api = format!("{module}!{name}");
    let call = StubCall {
        module,
        name,
        caller: env.caller(),
        context: env.context,
        arguments: Vec::new(),
        failure_value: None,
    };
    env.ext.get_or_default::<ApiDiagnostics>().record(call);
    warn_unavailable(
        env,
        &api,
        "fixed system export has no implemented frontend or verified ABI",
    );
    Outcome::Fail(format!(
        "unimplemented: {api} (fixed system export; unknown ABI cannot return)"
    ))
}
