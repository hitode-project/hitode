//! Input for the quick radial, the ring of shortcuts the launcher overlay
//! draws over the game. Touch gestures ([`crate::mobile::Gestures`]) and
//! controllers ([`crate::gamepad::GamepadEngine`]) both summon and steer it;
//! the overlay alone decides which slot a direction picks and what it does.

/// One step of a radial gesture, in the order a host reports them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RadialInput {
    /// The radial may open soon: the host shows its hidden overlay now, so
    /// the radial's first frame is not late.
    Prepare,
    /// What was prepared will not open: the overlay may hide again.
    Unprepare,
    /// The radial opens. Haptics are the host's.
    Open,
    /// A pen opened the radial at a point, in points from the presented
    /// frame's top-left; it waits for the tip to choose and is never aimed.
    OpenAt { x: f32, y: f32 },
    /// Where the radial is pointed: fingers' travel from where it opened, in
    /// points, or a stick's deflection in `[-1, 1]`; `y` grows downwards.
    Aim { x: f32, y: f32 },
    /// The fingers lifted or the button was let go: act on the aim.
    Release,
    /// The gesture ended without a choice.
    Cancel,
}
