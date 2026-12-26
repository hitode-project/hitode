//! Single-use WebAssembly instance for the report Worker. JavaScript copies
//! one bounded JSON request into INPUT, then calls validate synchronously.
#![cfg(target_arch = "wasm32")]

const LIMIT: usize = 256 * 1024;

#[unsafe(no_mangle)]
pub static mut INPUT: [u8; LIMIT] = [0; LIMIT];

#[unsafe(no_mangle)]
pub extern "C" fn validate(len: usize) -> bool {
    if len > LIMIT {
        return false;
    }
    // SAFETY: The Worker creates a fresh instance for each request. No host
    // callbacks or concurrent writers can touch this buffer during validation.
    let bytes = unsafe { &INPUT[..len] };
    let Ok(report) = serde_json::from_slice::<adv_report::Report>(bytes) else {
        return false;
    };
    let hex = |s: &str, n| s.len() == n && s.bytes().all(|c| c.is_ascii_hexdigit());
    hex(&report.dedupe_key, 16)
        && hex(&report.game.exe_sha256, 64)
        && report.issues.len() <= 10
        && report
            .perf_issues
            .as_ref()
            .is_none_or(|p| p.len() <= 6 && report.issues.contains(&adv_report::Issue::Stutter))
        && report.validate().is_ok()
}
