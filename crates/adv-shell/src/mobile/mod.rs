//! Platform-neutral mobile input and lifecycle policy.
pub(crate) mod touch;
pub use touch::{TouchAction, client_point, magnification, position};
mod lifecycle;
pub use lifecycle::{Lifecycle, State};
mod gesture;
pub use gesture::{Button, ButtonState, Gesture, Gestures, TouchMode, mouse};
mod ctrl_lock;
pub use ctrl_lock::{CtrlLock, Touch as CtrlLockTouch};
mod keys;
pub use keys::{key_message, overlay_key, overlay_scan_code};
mod layout;
pub use layout::{Insets, Layout, Occlusion, Rect, iphone_housing};
