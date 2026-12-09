//! Unix libraries bind `ntdll.so` system calls directly to the host dispatcher,
//! so user-mode inline hooks on `ntdll.dll` do not intercept `win32u.so`.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

#[path = "../../adv-nt/tests/common/mod.rs"]
mod common;

use adv_machine::RunResult;

// spec: WINE-UNIX-2
#[test]
fn unix_syscalls_bypass_ntdll_pe_inline_hooks() {
    let Some((result, output)) = common::run_probe_on(
        "unix_syscall_bypass.exe",
        false,
        adv_unix::Platform,
        adv_unix::install,
    ) else {
        return;
    };
    assert!(
        matches!(result, RunResult::Exited(0)),
        "{result:?}\n{output}"
    );
    assert_eq!(
        output.lines().collect::<Vec<_>>(),
        ["pe=0xc0000022 hits_pe=1 hits_win32u=1 listed=1"]
    );
}
