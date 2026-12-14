//! The overlay's locked Ctrl, a visual novel's skip held down by a quick
//! radial slot or an on-screen key. `game_lock_ctrl` locks and unlocks it.
//! It also lets go when a finger touches the game (the touch is swallowed),
//! when a controller presses A or R1 (the press is swallowed too), and on
//! a pause. Each of these tells the overlay with `ctrl_unlocked`.

use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter};

static LOCKED: AtomicBool = AtomicBool::new(false);

/// Records a lock the overlay set or cleared.
pub fn set(locked: bool) {
    LOCKED.store(locked, Ordering::Release);
}

/// Whether Ctrl was locked; it is not afterwards.
pub fn take() -> bool {
    LOCKED.swap(false, Ordering::AcqRel)
}

/// Ctrl let go on its own: the overlay clears its locked keys.
pub fn unlocked(app: &AppHandle) {
    LOCKED.store(false, Ordering::Release);
    let _ = app.emit("ctrl_unlocked", ());
}
