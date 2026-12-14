//! Stylus input shared by mobile hosts (AND-APP-14). The pen is a precise
//! mouse: its tip presses the left button where it lands and drags until it
//! lifts, with none of the finger rules (slop, long press, wheel). A pen in
//! hover range moves the mouse and shows the cursor. Positions are view
//! pixels and timestamps monotonic milliseconds, as in [`super::Gestures`].
//!
//! Buttons, read from whatever the pen reports rather than its brand:
//!
//! - Hovering, a click of the side button (the tip never touching) clicks
//!   right where the pen hovers. Holding it shows the right-click cursor,
//!   and after [`SIDE_HOLD_MS`] opens the quick radial at the pen, which then
//!   waits for the tip to choose. A click of the side button with the pen's
//!   radial open dismisses it instead.
//! - The tip touching with the side button held clicks right there, or
//!   opens the radial there when it stays down for [`SIDE_HOLD_MS`].
//! - A side button press ends without a click when the pen leaves hover
//!   range or the window loses focus while it is held: the system took it.
//! - The second side button held makes the tip press the middle button, and
//!   the eraser end presses the right one.
//!
//! Palms: while the tip touches, fingers are ignored. For [`PALM_MS`] after
//! the pen was last seen, so are wide contacts ([`PALM_RADIUS_POINTS`]),
//! which are a hand coming to rest. A pen only hovering leaves fingers
//! alone, so two-finger gestures still work with a pen in hand.
use super::gesture::{Button, CLICK_MS, Gesture};

/// How long a side button is held, or the tip held down with it, before the
/// quick radial opens.
pub const SIDE_HOLD_MS: u64 = 500;
/// How long after the pen was last seen a wide contact is taken for a palm.
pub const PALM_MS: u64 = 500;
/// A contact at least this wide (its major radius) is taken for a palm.
pub const PALM_RADIUS_POINTS: f32 = 40.0;

/// Which end of the pen touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenTool {
    Tip,
    Eraser,
}

/// The pen's barrel buttons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PenButtons {
    pub primary: bool,
    pub secondary: bool,
}

/// How the mouse cursor shows: as an arrow, or as the right-click cursor
/// while a pen's side button is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorStyle {
    Arrow,
    /// The side button is held: the tip clicks right.
    Context,
}

/// What a pen event asks of the game view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PenOutput {
    /// Move the mouse to a point, or press or release a button there.
    Mouse(Gesture),
    /// Show the pen's cursor in this style, or hide it.
    Cursor(Option<CursorStyle>),
    /// The radial may open soon: wake the overlay ([`crate::radial::RadialInput::Prepare`]).
    Prepare,
    /// What was prepared will not open.
    Unprepare,
    /// Open the quick radial at this point, waiting for the tip to choose.
    OpenRadial(f32, f32),
    /// Dismiss the radial the pen opened.
    CloseRadial,
    Haptic,
}

/// The tip on the screen.
#[derive(Clone, Copy, Debug)]
struct Contact {
    at: (f32, f32),
    /// The button the tip pressed, or None while a side-button tap is
    /// still deciding between a right click and the radial.
    pressed: Option<Button>,
    since: u64,
    /// The side-button tap opened the radial: the tip does nothing more.
    spent: bool,
}

/// A side button press, held.
#[derive(Clone, Copy, Debug, Default)]
struct Side {
    since: u64,
    /// The tip touched, the radial opened, the pen left range or the
    /// window lost focus: letting go clicks nothing.
    spent: bool,
    /// It woke the overlay for the radial, which has not opened.
    prepared: bool,
}

#[derive(Default)]
pub struct Pen {
    hover: Option<(f32, f32)>,
    contact: Option<Contact>,
    side: Option<Side>,
    secondary: bool,
    /// The pen opened the radial and nothing has closed it yet.
    radial: bool,
    /// A click's button and when it may lift, so polling games see it.
    release: Option<(u64, Button)>,
    /// When the pen was last in range or touching.
    seen: Option<u64>,
}

impl Pen {
    /// The pen moved in hover range without touching.
    pub fn hover(&mut self, x: f32, y: f32, buttons: PenButtons, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        if !x.is_finite() || !y.is_finite() {
            return out;
        }
        self.seen = Some(now);
        let entered = self.hover.replace((x, y)).is_none();
        if self.contact.is_none() {
            out.push(PenOutput::Mouse(Gesture::Point(x, y)));
        }
        self.buttons(buttons, now, &mut out);
        if entered {
            out.push(PenOutput::Cursor(Some(self.cursor())));
        }
        out
    }

    /// The pen left hover range.
    pub fn hover_exit(&mut self, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        if self.hover.take().is_some() {
            self.seen = Some(now);
            out.push(PenOutput::Cursor(None));
        }
        if self.contact.is_none() {
            self.spend_side(&mut out);
        }
        out
    }

    /// The tip or the eraser touched the screen.
    pub fn down(
        &mut self,
        x: f32,
        y: f32,
        tool: PenTool,
        buttons: PenButtons,
        now: u64,
    ) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        if !x.is_finite() || !y.is_finite() {
            return out;
        }
        self.seen = Some(now);
        self.flush_release(&mut out);
        if let Some(contact) = self.contact.take() {
            Self::lift(contact, &mut out);
        }
        // The tip reached the game, so the radial it opened is gone.
        self.radial = false;
        self.buttons(buttons, now, &mut out);
        if self.hover.take().is_some() {
            out.push(PenOutput::Cursor(None));
        }
        out.push(PenOutput::Mouse(Gesture::Point(x, y)));
        let side = match &mut self.side {
            Some(side) if tool == PenTool::Tip => {
                side.spent = true;
                true
            }
            _ => false,
        };
        let pressed = match tool {
            _ if side => None,
            PenTool::Eraser => Some(Button::Right),
            PenTool::Tip if self.secondary => Some(Button::Middle),
            PenTool::Tip => Some(Button::Left),
        };
        if let Some(button) = pressed {
            out.push(PenOutput::Mouse(Gesture::Press(button)));
        }
        self.contact = Some(Contact {
            at: (x, y),
            pressed,
            since: now,
            spent: false,
        });
        out
    }

    /// The tip moved on the screen.
    pub fn moved(&mut self, x: f32, y: f32, buttons: PenButtons, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        if !x.is_finite() || !y.is_finite() {
            return out;
        }
        self.seen = Some(now);
        self.buttons(buttons, now, &mut out);
        if let Some(contact) = &mut self.contact
            && contact.pressed.is_some()
        {
            contact.at = (x, y);
            out.push(PenOutput::Mouse(Gesture::Point(x, y)));
        }
        out
    }

    /// The tip lifted from the screen.
    pub fn up(&mut self, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        self.seen = Some(now);
        let Some(contact) = self.contact.take() else {
            return out;
        };
        match contact.pressed {
            Some(button) => self.click_end(button, contact.since, now, &mut out),
            None if contact.spent => {}
            None => {
                // A side-button tap: a right click where the tip landed.
                self.flush_release(&mut out);
                out.push(PenOutput::Mouse(Gesture::Point(contact.at.0, contact.at.1)));
                out.push(PenOutput::Mouse(Gesture::Press(Button::Right)));
                self.release = Some((now + CLICK_MS, Button::Right));
            }
        }
        out
    }

    /// The system took the touch back, as a palm or a gesture.
    pub fn cancel(&mut self, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        self.flush_release(&mut out);
        if let Some(contact) = self.contact.take() {
            Self::lift(contact, &mut out);
        }
        out
    }

    /// The pen's barrel buttons changed, as reported apart from motion.
    pub fn set_buttons(&mut self, buttons: PenButtons, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        self.buttons(buttons, now, &mut out);
        out
    }

    /// The window lost focus, perhaps to a system panel the side button
    /// summoned: that press clicks nothing, and the pen's radial closes.
    pub fn focus_lost(&mut self, now: u64) -> Vec<PenOutput> {
        let mut out = self.tick(now);
        self.spend_side(&mut out);
        if std::mem::take(&mut self.radial) {
            out.push(PenOutput::CloseRadial);
        }
        out
    }

    /// The overlay closed the radial, whoever opened it.
    pub fn radial_closed(&mut self) {
        self.radial = false;
    }

    /// Resets all pen state (e.g. on pause), returning any `Unprepare` or
    /// `CloseRadial` needed so the overlay does not stay stuck open or awake.
    pub fn reset(&mut self) -> Vec<PenOutput> {
        let mut out = Vec::new();
        if self.side.as_ref().is_some_and(|s| s.prepared) {
            out.push(PenOutput::Unprepare);
        }
        if self.radial {
            out.push(PenOutput::CloseRadial);
        }
        *self = Self::default();
        out
    }

    /// Whether a finger landing now with this major radius, in points
    /// (zero when unknown), is a palm to ignore.
    pub fn palm(&self, radius: f32, now: u64) -> bool {
        self.contact.is_some()
            || (radius >= PALM_RADIUS_POINTS
                && (self.hover.is_some() || self.seen.is_some_and(|at| now < at + PALM_MS)))
    }

    /// Whether the tip is on the screen.
    pub fn touching(&self) -> bool {
        self.contact.is_some()
    }

    /// When `tick` next has work, if ever.
    pub fn deadline(&self) -> Option<u64> {
        let hold = self
            .side
            .filter(|s| !s.spent)
            .map(|s| s.since + SIDE_HOLD_MS);
        let tap = self
            .contact
            .filter(|c| c.pressed.is_none() && !c.spent && self.side.is_some())
            .map(|c| c.since + SIDE_HOLD_MS);
        [
            self.release.map(|r| r.0),
            hold.filter(|_| self.contact.is_none()),
            tap,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Fires the timers due by `now`: a click's release and the radial.
    pub fn tick(&mut self, now: u64) -> Vec<PenOutput> {
        let mut out = Vec::new();
        if let Some((at, button)) = self.release
            && at <= now
        {
            self.release = None;
            out.push(PenOutput::Mouse(Gesture::Release(button)));
        }
        if let Some(contact) = &mut self.contact
            && contact.pressed.is_none()
            && !contact.spent
            && self.side.is_some()
            && now >= contact.since + SIDE_HOLD_MS
        {
            contact.spent = true;
            self.radial = true;
            if let Some(side) = &mut self.side {
                side.prepared = false;
            }
            out.push(PenOutput::OpenRadial(contact.at.0, contact.at.1));
            out.push(PenOutput::Haptic);
        }
        if self.contact.is_none()
            && let (Some(side), Some((x, y))) = (&mut self.side, self.hover)
            && !side.spent
            && now >= side.since + SIDE_HOLD_MS
        {
            side.spent = true;
            side.prepared = false;
            self.radial = true;
            out.push(PenOutput::OpenRadial(x, y));
            out.push(PenOutput::Haptic);
        }
        out
    }

    fn cursor(&self) -> CursorStyle {
        if self.side.is_some() {
            CursorStyle::Context
        } else {
            CursorStyle::Arrow
        }
    }

    fn buttons(&mut self, buttons: PenButtons, now: u64, out: &mut Vec<PenOutput>) {
        self.secondary = buttons.secondary;
        match (self.side.is_some(), buttons.primary) {
            (false, true) => {
                // A press with the pen's radial open dismisses it.
                let spent = std::mem::take(&mut self.radial);
                if spent {
                    out.push(PenOutput::CloseRadial);
                }
                let spent = spent || (self.hover.is_none() && self.contact.is_none());
                if !spent {
                    out.push(PenOutput::Prepare);
                }
                self.side = Some(Side {
                    since: now,
                    spent,
                    prepared: !spent,
                });
            }
            (true, false) => {
                let side = self.side.take().unwrap_or_default();
                if side.prepared {
                    out.push(PenOutput::Unprepare);
                }
                if !side.spent
                    && self.contact.is_none()
                    && let Some((x, y)) = self.hover
                {
                    self.flush_release(out);
                    out.push(PenOutput::Mouse(Gesture::Point(x, y)));
                    out.push(PenOutput::Mouse(Gesture::Press(Button::Right)));
                    self.release = Some((now + CLICK_MS, Button::Right));
                }
            }
            _ => return,
        }
        if self.hover.is_some() {
            out.push(PenOutput::Cursor(Some(self.cursor())));
        }
    }

    /// The side button press will click nothing, and the radial will not open
    /// from the hover.
    fn spend_side(&mut self, out: &mut Vec<PenOutput>) {
        if let Some(side) = &mut self.side {
            side.spent = true;
            if std::mem::take(&mut side.prepared) {
                out.push(PenOutput::Unprepare);
            }
        }
    }

    /// Lets go of a click's button once it has been held for [`CLICK_MS`].
    fn click_end(&mut self, button: Button, since: u64, now: u64, out: &mut Vec<PenOutput>) {
        if now >= since + CLICK_MS {
            out.push(PenOutput::Mouse(Gesture::Release(button)));
        } else {
            self.release = Some((since + CLICK_MS, button));
        }
    }

    fn flush_release(&mut self, out: &mut Vec<PenOutput>) {
        if let Some((_, button)) = self.release.take() {
            out.push(PenOutput::Mouse(Gesture::Release(button)));
        }
    }

    fn lift(contact: Contact, out: &mut Vec<PenOutput>) {
        if let Some(button) = contact.pressed {
            out.push(PenOutput::Mouse(Gesture::Release(button)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PenOutput::{CloseRadial, Cursor, Haptic, Mouse, OpenRadial, Prepare, Unprepare};

    const NONE: PenButtons = PenButtons {
        primary: false,
        secondary: false,
    };
    const SIDE: PenButtons = PenButtons {
        primary: true,
        secondary: false,
    };
    const SECOND: PenButtons = PenButtons {
        primary: false,
        secondary: true,
    };

    fn point(x: f32, y: f32) -> PenOutput {
        Mouse(Gesture::Point(x, y))
    }
    fn press(button: Button) -> PenOutput {
        Mouse(Gesture::Press(button))
    }
    fn release(button: Button) -> PenOutput {
        Mouse(Gesture::Release(button))
    }

    #[test]
    fn the_tip_presses_left_at_once_and_drags_without_wheel() {
        let mut pen = Pen::default();
        assert_eq!(
            pen.down(10.0, 20.0, PenTool::Tip, NONE, 0),
            [point(10.0, 20.0), press(Button::Left)]
        );
        // A long vertical stroke drags; it never turns the wheel.
        assert_eq!(pen.moved(10.0, 400.0, NONE, 50), [point(10.0, 400.0)]);
        assert_eq!(pen.moved(10.0, 900.0, NONE, 600), [point(10.0, 900.0)]);
        assert_eq!(pen.up(650), [release(Button::Left)]);
    }

    #[test]
    fn a_quick_tap_holds_its_button_for_polling_games() {
        let mut pen = Pen::default();
        pen.down(1.0, 1.0, PenTool::Tip, NONE, 0);
        assert!(pen.up(20).is_empty());
        assert_eq!(pen.deadline(), Some(CLICK_MS));
        assert_eq!(pen.tick(CLICK_MS), [release(Button::Left)]);
        // Landing again before the hold ends lets the last click go first.
        pen.down(1.0, 1.0, PenTool::Tip, NONE, 200);
        pen.up(210);
        assert_eq!(
            pen.down(2.0, 2.0, PenTool::Tip, NONE, 220),
            [release(Button::Left), point(2.0, 2.0), press(Button::Left)]
        );
    }

    #[test]
    fn hovering_moves_the_mouse_and_shows_the_cursor() {
        let mut pen = Pen::default();
        assert_eq!(
            pen.hover(5.0, 6.0, NONE, 0),
            [point(5.0, 6.0), Cursor(Some(CursorStyle::Arrow))]
        );
        assert_eq!(pen.hover(7.0, 6.0, NONE, 10), [point(7.0, 6.0)]);
        assert_eq!(pen.hover_exit(20), [Cursor(None)]);
    }

    #[test]
    fn the_eraser_and_second_button_press_right_and_middle() {
        let mut pen = Pen::default();
        assert_eq!(
            pen.down(1.0, 1.0, PenTool::Eraser, NONE, 0),
            [point(1.0, 1.0), press(Button::Right)]
        );
        assert_eq!(pen.up(200), [release(Button::Right)]);
        assert_eq!(
            pen.down(1.0, 1.0, PenTool::Tip, SECOND, 300),
            [point(1.0, 1.0), press(Button::Middle)]
        );
        assert_eq!(pen.up(500), [release(Button::Middle)]);
    }

    #[test]
    fn a_hovering_side_click_clicks_right_where_the_pen_hovers() {
        let mut pen = Pen::default();
        pen.hover(30.0, 40.0, NONE, 0);
        // Pressing wakes the overlay, as the radial may follow.
        assert_eq!(
            pen.set_buttons(SIDE, 100),
            [Prepare, Cursor(Some(CursorStyle::Context))]
        );
        assert_eq!(
            pen.set_buttons(NONE, 300),
            [
                Unprepare,
                point(30.0, 40.0),
                press(Button::Right),
                Cursor(Some(CursorStyle::Arrow))
            ]
        );
        assert_eq!(pen.tick(300 + CLICK_MS), [release(Button::Right)]);
    }

    #[test]
    fn holding_the_side_button_opens_the_radial_at_once_and_keeps_it() {
        let mut pen = Pen::default();
        pen.hover(30.0, 40.0, NONE, 0);
        pen.hover(30.0, 40.0, SIDE, 100);
        assert_eq!(pen.deadline(), Some(100 + SIDE_HOLD_MS));
        assert_eq!(
            pen.tick(100 + SIDE_HOLD_MS),
            [OpenRadial(30.0, 40.0), Haptic]
        );
        // Letting go chooses nothing and clicks nothing; the radial stays.
        assert_eq!(
            pen.set_buttons(NONE, 900),
            [Cursor(Some(CursorStyle::Arrow))]
        );
        // Another click of the side button dismisses it without a click.
        assert_eq!(
            pen.set_buttons(SIDE, 1000),
            [CloseRadial, Cursor(Some(CursorStyle::Context))]
        );
        assert_eq!(
            pen.set_buttons(NONE, 1100),
            [Cursor(Some(CursorStyle::Arrow))]
        );
        // Once it is gone, a click clicks right again.
        assert_eq!(pen.set_buttons(SIDE, 1200).len(), 2);
        assert!(pen.set_buttons(NONE, 1300).contains(&press(Button::Right)));
    }

    #[test]
    fn a_radial_closed_by_the_overlay_leaves_the_next_click_alone() {
        let mut pen = Pen::default();
        pen.hover(0.0, 0.0, SIDE, 0);
        pen.tick(SIDE_HOLD_MS);
        pen.set_buttons(NONE, 600);
        pen.radial_closed();
        pen.set_buttons(SIDE, 700);
        assert!(pen.set_buttons(NONE, 800).contains(&press(Button::Right)));
    }

    #[test]
    fn the_tip_with_the_side_button_clicks_right_or_opens_the_radial() {
        let mut pen = Pen::default();
        pen.hover(0.0, 0.0, SIDE, 0);
        // Touching within the hold: a right click where the tip landed.
        assert_eq!(
            pen.down(8.0, 9.0, PenTool::Tip, SIDE, 100),
            [Cursor(None), point(8.0, 9.0)]
        );
        assert_eq!(pen.deadline(), Some(100 + SIDE_HOLD_MS));
        assert_eq!(pen.up(200), [point(8.0, 9.0), press(Button::Right)]);
        assert_eq!(pen.tick(200 + CLICK_MS), [release(Button::Right)]);
        // Letting go of the side button after a touch clicks nothing more.
        pen.hover(0.0, 0.0, SIDE, 400);
        assert!(!pen.set_buttons(NONE, 450).contains(&press(Button::Right)));

        // A tip held with the side button opens the radial there.
        pen.down(3.0, 4.0, PenTool::Tip, SIDE, 1000);
        assert_eq!(
            pen.tick(1000 + SIDE_HOLD_MS),
            [OpenRadial(3.0, 4.0), Haptic]
        );
        assert!(pen.up(1600).is_empty());
    }

    #[test]
    fn a_side_press_the_system_took_clicks_nothing() {
        // The pen left hover range while the button was held.
        let mut pen = Pen::default();
        pen.hover(0.0, 0.0, SIDE, 0);
        assert_eq!(pen.hover_exit(100), [Cursor(None), Unprepare]);
        assert!(pen.tick(SIDE_HOLD_MS).is_empty());
        pen.hover(0.0, 0.0, SIDE, 600);
        assert!(!pen.set_buttons(NONE, 700).contains(&press(Button::Right)));

        // The window lost focus to a system panel.
        let mut pen = Pen::default();
        pen.hover(0.0, 0.0, SIDE, 0);
        assert_eq!(pen.focus_lost(100), [Unprepare]);
        assert!(pen.tick(SIDE_HOLD_MS).is_empty());
        assert!(!pen.set_buttons(NONE, 700).contains(&press(Button::Right)));
    }

    #[test]
    fn losing_focus_closes_the_pens_radial() {
        let mut pen = Pen::default();
        pen.hover(0.0, 0.0, SIDE, 0);
        pen.tick(SIDE_HOLD_MS);
        assert_eq!(pen.focus_lost(600), [CloseRadial]);
    }

    #[test]
    fn fingers_are_palms_while_the_tip_touches_or_wide_just_after() {
        let mut pen = Pen::default();
        assert!(!pen.palm(60.0, 0));
        pen.down(0.0, 0.0, PenTool::Tip, NONE, 0);
        assert!(pen.palm(5.0, 10));
        pen.up(200);
        // A narrow finger works at once; a wide contact is a resting hand.
        assert!(!pen.palm(10.0, 210));
        assert!(pen.palm(PALM_RADIUS_POINTS, 210));
        assert!(!pen.palm(PALM_RADIUS_POINTS, 200 + PALM_MS));
        // Hovering leaves fingers alone, but not a resting hand.
        pen.hover(0.0, 0.0, NONE, 2000);
        assert!(!pen.palm(10.0, 5000));
        assert!(pen.palm(60.0, 5000));
    }

    #[test]
    fn a_cancelled_touch_lets_go_of_its_button() {
        let mut pen = Pen::default();
        pen.down(0.0, 0.0, PenTool::Tip, NONE, 0);
        assert_eq!(pen.cancel(10), [release(Button::Left)]);
        assert!(!pen.touching());
    }

    #[test]
    fn a_side_click_during_a_pending_tap_release_flushes_the_left_button() {
        let mut pen = Pen::default();
        pen.down(10.0, 20.0, PenTool::Tip, NONE, 0);
        assert!(pen.up(20).is_empty());
        // Within CLICK_MS, hover and click the side button.
        pen.hover(30.0, 40.0, SIDE, 40);
        let out = pen.set_buttons(NONE, 60);
        assert_eq!(
            out,
            [
                Unprepare,
                release(Button::Left),
                Mouse(Gesture::Point(30.0, 40.0)),
                press(Button::Right),
                Cursor(Some(CursorStyle::Arrow)),
            ]
        );
        assert_eq!(pen.tick(60 + CLICK_MS), [release(Button::Right)]);
    }

    #[test]
    fn releasing_the_side_button_while_the_tip_stays_down_cancels_the_radial() {
        let mut pen = Pen::default();
        pen.hover(10.0, 10.0, SIDE, 0);
        pen.down(10.0, 10.0, PenTool::Tip, SIDE, 50);
        assert_eq!(pen.deadline(), Some(50 + SIDE_HOLD_MS));
        // Side button lifts before SIDE_HOLD_MS while tip stays down.
        assert_eq!(pen.set_buttons(NONE, 200), [Unprepare]);
        assert_eq!(pen.deadline(), None);
        assert!(pen.tick(50 + SIDE_HOLD_MS).is_empty());
        // Lifting the tip still completes the right click.
        assert_eq!(
            pen.up(600),
            [Mouse(Gesture::Point(10.0, 10.0)), press(Button::Right)]
        );
    }

    #[test]
    fn reset_unprepares_and_closes_any_active_radial() {
        let mut pen = Pen::default();
        pen.hover(10.0, 10.0, SIDE, 0);
        assert_eq!(pen.reset(), [Unprepare]);

        pen.hover(10.0, 10.0, SIDE, 100);
        pen.tick(100 + SIDE_HOLD_MS);
        assert_eq!(pen.reset(), [CloseRadial]);
    }
}
