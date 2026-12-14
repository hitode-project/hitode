//! Forwards the quick radial's input ([`RadialInput`]) to the overlay as
//! `radial` events, which pick and run the slot (src/lib/radial.ts). The
//! wake-ups (`Prepare` and `Unprepare`) stay with the host, which shows or
//! hides the overlay webview for them.

use adv_shell::radial::RadialInput;
use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// What steers the radial: fingers aim in points, a stick in `[-1, 1]`; a
/// pen opens it at a point and taps a slot.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Touch,
    Pad,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Pen,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RadialEvent {
    /// `open`, `aim`, `release` or `cancel`.
    phase: &'static str,
    source: Source,
    x: f32,
    y: f32,
}

pub fn emit(app: &AppHandle, input: RadialInput, source: Source) {
    let (phase, x, y) = match input {
        RadialInput::Prepare | RadialInput::Unprepare => return,
        RadialInput::Open => ("open", 0.0, 0.0),
        RadialInput::OpenAt { x, y } => ("open", x, y),
        RadialInput::Aim { x, y } => ("aim", x, y),
        RadialInput::Release => ("release", 0.0, 0.0),
        RadialInput::Cancel => ("cancel", 0.0, 0.0),
    };
    let _ = app.emit(
        "radial",
        RadialEvent {
            phase,
            source,
            x,
            y,
        },
    );
}
