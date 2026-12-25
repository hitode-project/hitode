//! A mouse or trackpad pointer shared by mobile hosts (AND-APP-14). Unlike
//! a finger it already is a mouse: it moves without pressing, its buttons
//! press at once and hold until they lift, and its wheel turns the guest's.
//! Positions are view pixels.
use super::gesture::{Button, Gesture, NOTCH_POINTS};

/// The buttons a pointer holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseButtons {
    pub left: bool,
    pub right: bool,
    pub middle: bool,
}

impl MouseButtons {
    pub fn any(self) -> bool {
        self != Self::default()
    }

    fn each(self) -> [(Button, bool); 3] {
        [
            (Button::Left, self.left),
            (Button::Right, self.right),
            (Button::Middle, self.middle),
        ]
    }
}

/// How far a wheel turned; positive is away from the user, as WM_MOUSEWHEEL
/// counts it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WheelTurn {
    /// Notches, whole or (from a high-resolution wheel) in part.
    Notches(f32),
    /// A trackpad's travel in points.
    Points(f32),
    /// One step of a wheel whose size the system scaled: a notch, whatever
    /// its length.
    Step(f32),
}

#[derive(Default)]
pub struct Mouse {
    held: MouseButtons,
    /// Turn short of a whole notch, in notches.
    wheel: f32,
}

impl Mouse {
    pub fn held(&self) -> MouseButtons {
        self.held
    }

    /// The pointer is at a point with these buttons held. A `swallowed`
    /// press moves the mouse and clicks nothing.
    pub fn update(
        &mut self,
        x: f32,
        y: f32,
        buttons: MouseButtons,
        swallowed: bool,
    ) -> Vec<Gesture> {
        let before = std::mem::replace(&mut self.held, buttons);
        let mut out = Vec::new();
        if x.is_finite() && y.is_finite() {
            out.push(Gesture::Point(x, y));
        }
        if !swallowed {
            for ((button, was), (_, is)) in before.each().into_iter().zip(buttons.each()) {
                match (was, is) {
                    (false, true) => out.push(Gesture::Press(button)),
                    (true, false) => out.push(Gesture::Release(button)),
                    _ => {}
                }
            }
        }
        out
    }

    /// Whole notches to turn; the rest waits for the next event, because
    /// games count WHEEL_DELTA units.
    pub fn wheel(&mut self, turn: WheelTurn) -> Option<Gesture> {
        let turn = match turn {
            WheelTurn::Notches(notches) => notches,
            WheelTurn::Points(points) => points / NOTCH_POINTS,
            WheelTurn::Step(0.0) => 0.0,
            WheelTurn::Step(step) => step.signum(),
        };
        if !turn.is_finite() || turn == 0.0 {
            return None;
        }
        if turn * self.wheel < 0.0 {
            self.wheel = 0.0;
        }
        self.wheel += turn;
        let notches = self.wheel.trunc();
        self.wheel -= notches;
        (notches != 0.0).then_some(Gesture::Scroll(notches as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Gesture::{Point, Press, Release, Scroll};

    const NONE: MouseButtons = MouseButtons {
        left: false,
        right: false,
        middle: false,
    };
    const LEFT: MouseButtons = MouseButtons { left: true, ..NONE };
    const RIGHT: MouseButtons = MouseButtons {
        right: true,
        ..NONE
    };

    // spec: AND-APP-14
    #[test]
    fn a_pointer_hovers_and_presses_each_button_at_once() {
        let mut m = Mouse::default();
        assert_eq!(m.update(1., 2., NONE, false), [Point(1., 2.)]);
        assert_eq!(
            m.update(1., 2., RIGHT, false),
            [Point(1., 2.), Press(Button::Right)]
        );
        assert_eq!(
            m.update(1., 2., NONE, false),
            [Point(1., 2.), Release(Button::Right)]
        );
        // A horizontal drag starts without a hold.
        m.update(1., 2., LEFT, false);
        assert_eq!(m.update(90., 2., LEFT, false), [Point(90., 2.)]);
        let both = MouseButtons {
            middle: true,
            ..LEFT
        };
        assert_eq!(
            m.update(90., 2., both, false),
            [Point(90., 2.), Press(Button::Middle)]
        );
        assert_eq!(
            m.update(90., 2., NONE, false),
            [
                Point(90., 2.),
                Release(Button::Left),
                Release(Button::Middle)
            ]
        );
    }

    // spec: AND-APP-14
    #[test]
    fn a_swallowed_press_only_moves() {
        let mut m = Mouse::default();
        assert_eq!(m.update(1., 2., LEFT, true), [Point(1., 2.)]);
        assert_eq!(m.update(1., 2., NONE, true), [Point(1., 2.)]);
        assert!(!m.held().any());
    }

    // spec: AND-APP-14
    #[test]
    fn the_wheel_sends_whole_notches() {
        let mut m = Mouse::default();
        assert_eq!(m.wheel(WheelTurn::Notches(1.0)), Some(Scroll(1)));
        assert_eq!(m.wheel(WheelTurn::Notches(-2.0)), Some(Scroll(-2)));
        assert_eq!(m.wheel(WheelTurn::Points(10.0)), None);
        assert_eq!(m.wheel(WheelTurn::Points(10.0)), Some(Scroll(1)));
        // Turning back starts afresh.
        assert_eq!(m.wheel(WheelTurn::Points(-15.0)), None);
        assert_eq!(m.wheel(WheelTurn::Points(-1.0)), Some(Scroll(-1)));
        assert_eq!(m.wheel(WheelTurn::Step(-3.0)), Some(Scroll(-1)));
        assert_eq!(m.wheel(WheelTurn::Step(0.0)), None);
        assert_eq!(m.wheel(WheelTurn::Notches(f32::NAN)), None);
    }
}
