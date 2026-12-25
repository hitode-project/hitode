//! Exercise the first competing wake with preemption enabled. Virtual time
//! runs until a block and cannot expose a handoff between consecutive alerts.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

mod common;

use adv_machine::RunResult;

// spec: NT-PROC-2, PROC-MACH-5, WINE-THR-1
#[test]
fn bare_alerts_coalesce_when_the_first_alert_arms_preemption() {
    let Some((result, output)) = common::run_probe("sync-wake.exe", true) else {
        return;
    };
    assert!(matches!(result, RunResult::Exited(0)), "{result:?}");
    assert_eq!(output.trim(), "alerts=1 timer=1 apcs=3");
}
