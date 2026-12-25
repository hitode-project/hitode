//! Touch gestures shared by mobile hosts (AND-APP-14). Positions are view
//! pixels, distances are given in points and scaled by `set_scale`, and
//! timestamps are monotonic milliseconds.
//!
//! Direct mode: a tap clicks left at its point, a one-finger vertical swipe
//! turns the wheel (horizontal swipes without a hold are ignored), and a
//! finger held still for the long-press time presses the left button there
//! with a light haptic tick and drags until it lifts. Trackpad mode moves a
//! cursor with one finger (past a small micro-jitter deadzone); a tap clicks
//! at the cursor, and either a held finger or a double-tap-and-drag drags
//! from it. In both, two fingers moving turn the wheel, a two-finger tap
//! clicks right and a three-finger tap asks for the keyboard.
//!
//! Two fingers resting together for [`RADIAL_MS`], or one finger held in the
//! letterbox around the game for the long-press time, open the quick radial
//! ([`RadialInput`]): the fingers' travel aims it and lifting them chooses.
//! The overlay is woken ahead of it, after [`RADIAL_PREPARE_MS`] of rest or
//! as soon as a finger lands in the letterbox.
//!
//! The timing follows Moonlight's touch handlers (moonlight-stream,
//! GPL-3.0-or-later; AbsoluteTouchContext and RelativeTouchContext): the
//! long press fires from a timer rather than the next move, clicks hold their
//! button for 100 ms so games that poll the button state see them, and a tap
//! landing near the previous one reuses its point, which steadies double
//! clicks.
use super::TouchAction;
use crate::radial::RadialInput;

/// Movement within this distance leaves a touch a tap or a long press.
pub const SLOP_POINTS: f32 = 10.0;
/// Micro-jitter within this distance does not drift the trackpad cursor while Pending.
pub const TRACKPAD_DEADZONE_POINTS: f32 = 3.0;
/// Finger travel per wheel notch.
pub const NOTCH_POINTS: f32 = 16.0;
pub const LONG_PRESS_MS: u64 = 350;
/// How long a click holds its button.
pub const CLICK_MS: u64 = 100;
/// A tap this soon after the last one, this close to it, clicks its point or starts a trackpad drag.
const DOUBLE_TAP_MS: u64 = 250;
const DOUBLE_TAP_POINTS: f32 = 20.0;
/// Two fingers resting this long open the quick radial.
pub const RADIAL_MS: u64 = 500;
/// Two fingers resting this long wake the overlay for the radial.
pub const RADIAL_PREPARE_MS: u64 = 300;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchMode {
    #[default]
    Direct,
    Trackpad,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    /// Only a mouse or a pen's second button presses it.
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// Move the mouse to this point (direct mode).
    Point(f32, f32),
    /// Move the trackpad cursor by this distance.
    Move(f32, f32),
    /// Press or release a button at the mouse position.
    Press(Button),
    Release(Button),
    /// Whole wheel notches, as games count WHEEL_DELTA units; positive when
    /// the fingers move down, which scrolls toward earlier content as on a
    /// touch screen.
    Scroll(i32),
    Keyboard,
    /// Light tactile confirmation when a long-press drag or the radial engages.
    Haptic,
    Radial(RadialInput),
}

/// What the fingers on the view are doing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Phase {
    /// One finger, still within the slop: a tap or a long press.
    #[default]
    Pending,
    Scrolling,
    /// The long press pressed the left button.
    Dragging,
    /// Trackpad cursor movement.
    Moving,
    /// Two or more fingers; `moved` rules out a tap.
    Chord {
        fingers: usize,
        moved: bool,
    },
    /// The quick radial, aimed by the first `fingers` pointers from the
    /// mean point where it opened.
    Radial {
        fingers: usize,
        origin: (f32, f32),
    },
    /// Fingers that no longer form a gesture, until all lift.
    Spent,
}

type Pointer = (i32, (f32, f32), (f32, f32));

#[derive(Default)]
pub struct Gestures {
    mode: TouchMode,
    /// View pixels per point; zero means one.
    scale: f32,
    /// Live pointers with their landing and latest positions.
    pointers: Vec<Pointer>,
    phase: Phase,
    /// Trackpad finger broke the micro-jitter deadzone while still Pending.
    pending_moved: bool,
    /// Trackpad finger landed within the double-tap window and may start a drag.
    tap_drag: bool,
    /// When the long press fires.
    long_press: Option<u64>,
    /// When a click's button comes back up.
    release: Option<(u64, Button)>,
    /// Wheel travel short of a whole notch, in notches.
    wheel: f32,
    /// Where and when the last tap clicked.
    last_tap: Option<(u64, (f32, f32))>,
    /// The presented frame in view pixels (x, y, width, height); a press
    /// outside it is in the letterbox.
    frame: Option<[f32; 4]>,
    /// The first finger landed in the letterbox.
    letterbox: bool,
    /// When resting fingers wake the overlay, and when they open the radial.
    radial_prepare: Option<u64>,
    radial_open: Option<u64>,
    /// The overlay was woken for a radial that has not opened yet.
    prepared: bool,
}

impl Gestures {
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// The presented frame in view pixels, as x, y, width and height.
    pub fn set_frame(&mut self, frame: [f32; 4]) {
        self.frame = Some(frame);
    }

    fn in_letterbox(&self, x: f32, y: f32) -> bool {
        self.frame.is_some_and(|[fx, fy, width, height]| {
            x < fx || y < fy || x >= fx + width || y >= fy + height
        })
    }

    /// Changes the mode; a gesture in progress ends.
    pub fn set_mode(&mut self, mode: TouchMode) -> Vec<Gesture> {
        let events = self.cancel_all();
        if self.mode != mode {
            self.last_tap = None;
        }
        self.mode = mode;
        events
    }

    /// When `tick` next has work, if ever.
    pub fn deadline(&self) -> Option<u64> {
        [
            self.long_press,
            self.release.map(|r| r.0),
            self.radial_prepare,
            self.radial_open,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Fires the long press and click releases due by `now`.
    pub fn tick(&mut self, now: u64) -> Vec<Gesture> {
        let mut events = Vec::new();
        if let Some((at, button)) = self.release
            && at <= now
        {
            self.release = None;
            events.push(Gesture::Release(button));
        }
        if self.radial_prepare.is_some_and(|at| at <= now) {
            self.radial_prepare = None;
            self.prepare(&mut events);
        }
        if self.radial_open.is_some_and(|at| at <= now) {
            self.radial_open = None;
            if let Phase::Chord {
                fingers,
                moved: false,
            } = self.phase
            {
                self.open_radial(fingers, &mut events);
            }
        }
        if self.long_press.is_some_and(|at| at <= now) {
            self.long_press = None;
            if self.phase == Phase::Pending && self.letterbox {
                self.open_radial(1, &mut events);
            } else if self.phase == Phase::Pending
                && let Some(&(_, origin, _)) = self.pointers.first()
            {
                self.phase = Phase::Dragging;
                self.pending_moved = false;
                self.tap_drag = false;
                self.last_tap = None;
                self.flush_release(&mut events);
                if self.mode == TouchMode::Direct {
                    events.push(Gesture::Point(origin.0, origin.1));
                }
                events.push(Gesture::Press(Button::Left));
                events.push(Gesture::Haptic);
            }
        }
        self.settle(&mut events);
        events
    }

    fn prepare(&mut self, events: &mut Vec<Gesture>) {
        if !self.prepared {
            self.prepared = true;
            events.push(Gesture::Radial(RadialInput::Prepare));
        }
    }

    /// Opens the radial for the first `fingers` pointers, from their mean point.
    fn open_radial(&mut self, fingers: usize, events: &mut Vec<Gesture>) {
        let Some(origin) = self.centroid(fingers) else {
            return;
        };
        self.phase = Phase::Radial { fingers, origin };
        self.prepared = false;
        self.last_tap = None;
        events.push(Gesture::Radial(RadialInput::Open));
        events.push(Gesture::Haptic);
    }

    fn centroid(&self, fingers: usize) -> Option<(f32, f32)> {
        let aiming = self.pointers.get(..fingers).filter(|p| !p.is_empty())?;
        let n = aiming.len() as f32;
        let (x, y) = aiming
            .iter()
            .fold((0.0, 0.0), |(x, y), p| (x + p.2.0, y + p.2.1));
        Some((x / n, y / n))
    }

    /// Drops radial timers the gesture outgrew, and lets the overlay hide
    /// again when a woken radial can no longer open.
    fn settle(&mut self, events: &mut Vec<Gesture>) {
        let resting = matches!(
            self.phase,
            Phase::Chord {
                fingers: 2,
                moved: false
            }
        );
        if !resting {
            self.radial_prepare = None;
            self.radial_open = None;
        }
        let letterbox_hold =
            self.phase == Phase::Pending && self.letterbox && self.long_press.is_some();
        if self.prepared && self.radial_open.is_none() && !letterbox_hold {
            self.prepared = false;
            events.push(Gesture::Radial(RadialInput::Unprepare));
        }
    }

    pub fn update(
        &mut self,
        id: i32,
        action: TouchAction,
        x: f32,
        y: f32,
        now: u64,
    ) -> Vec<Gesture> {
        if !matches!(action, TouchAction::Cancel) && (!x.is_finite() || !y.is_finite()) {
            return Vec::new();
        }
        let mut events = self.tick(now);
        events.extend(match action {
            TouchAction::Down => self.down(id, x, y, now),
            TouchAction::Move => self.moved(id, x, y),
            TouchAction::Up => self.up(id, x, y, now),
            TouchAction::Cancel => self.cancel(id),
        });
        self.settle(&mut events);
        events
    }

    fn points(&self, points: f32) -> f32 {
        points * if self.scale > 0.0 { self.scale } else { 1.0 }
    }

    fn down(&mut self, id: i32, x: f32, y: f32, now: u64) -> Vec<Gesture> {
        if self.pointers.iter().any(|p| p.0 == id) {
            return Vec::new();
        }
        if self.pointers.is_empty() {
            self.phase = Phase::Pending;
            self.wheel = 0.0;
            self.pending_moved = false;
            self.tap_drag = self.mode == TouchMode::Trackpad
                && self.last_tap.is_some_and(|(at, last)| {
                    now.saturating_sub(at) <= DOUBLE_TAP_MS
                        && (x - last.0).hypot(y - last.1) <= self.points(DOUBLE_TAP_POINTS)
                });
            self.long_press = Some(now + LONG_PRESS_MS);
            self.letterbox = self.in_letterbox(x, y);
            let mut events = Vec::new();
            if self.letterbox {
                self.prepare(&mut events);
            }
            self.pointers.push((id, (x, y), (x, y)));
            return events;
        } else {
            self.long_press = None;
            self.pending_moved = false;
            self.tap_drag = false;
            self.last_tap = None;
            self.phase = match self.phase {
                Phase::Pending => {
                    self.radial_prepare = Some(now + RADIAL_PREPARE_MS);
                    self.radial_open = Some(now + RADIAL_MS);
                    Phase::Chord {
                        fingers: 2,
                        moved: false,
                    }
                }
                Phase::Chord { fingers, moved } => Phase::Chord {
                    fingers: fingers + 1,
                    moved,
                },
                // A drag, scroll or cursor movement keeps its first finger.
                phase => phase,
            };
        }
        self.pointers.push((id, (x, y), (x, y)));
        Vec::new()
    }

    fn moved(&mut self, id: i32, x: f32, y: f32) -> Vec<Gesture> {
        let mut events = Vec::new();
        let slop = self.points(SLOP_POINTS);
        let primary = self.pointers.first().map(|p| p.0) == Some(id);
        let Some(p) = self.pointers.iter_mut().find(|p| p.0 == id) else {
            return events;
        };
        let (origin, last) = (p.1, p.2);
        // UIKit reports resting fingers too.
        if last == (x, y) {
            return events;
        }
        p.2 = (x, y);
        let dist = (x - origin.0).hypot(y - origin.1);
        let travelled = dist > slop;
        match self.phase {
            Phase::Pending if self.mode == TouchMode::Trackpad => {
                if travelled {
                    self.long_press = None;
                    if self.tap_drag {
                        self.tap_drag = false;
                        self.pending_moved = false;
                        self.last_tap = None;
                        self.phase = Phase::Dragging;
                        if self.release.is_some_and(|(_, b)| b == Button::Left) {
                            // Keep the preceding tap's Left press held without releasing it.
                            self.release = None;
                        } else {
                            self.flush_release(&mut events);
                            events.push(Gesture::Press(Button::Left));
                        }
                        events.push(Gesture::Move(x - origin.0, y - origin.1));
                    } else {
                        self.last_tap = None;
                        self.phase = Phase::Moving;
                        events.push(Gesture::Move(x - last.0, y - last.1));
                    }
                } else if !self.tap_drag
                    && (self.pending_moved || dist > self.points(TRACKPAD_DEADZONE_POINTS))
                {
                    // Suppress 1-3 pt touch wobble during taps and long-press holds,
                    // then track smoothly for fine cursor aiming.
                    self.pending_moved = true;
                    events.push(Gesture::Move(x - last.0, y - last.1));
                }
            }
            Phase::Pending if travelled => {
                self.long_press = None;
                self.last_tap = None;
                if (y - origin.1).abs() >= (x - origin.0).abs() {
                    self.phase = Phase::Scrolling;
                    self.scroll(y - origin.1, &mut events);
                } else {
                    self.phase = Phase::Spent;
                }
            }
            Phase::Scrolling if primary => self.scroll(y - last.1, &mut events),
            Phase::Dragging if primary => events.push(match self.mode {
                TouchMode::Direct => Gesture::Point(x, y),
                TouchMode::Trackpad => Gesture::Move(x - last.0, y - last.1),
            }),
            Phase::Moving if primary => events.push(Gesture::Move(x - last.0, y - last.1)),
            Phase::Radial { fingers, origin } => {
                if let Some(index) = self.pointers.iter().position(|p| p.0 == id)
                    && index < fingers
                    && let Some((cx, cy)) = self.centroid(fingers)
                {
                    let scale = self.points(1.0);
                    events.push(Gesture::Radial(RadialInput::Aim {
                        x: (cx - origin.0) / scale,
                        y: (cy - origin.1) / scale,
                    }));
                }
            }
            Phase::Chord { fingers, moved } => {
                let moved = moved || travelled;
                // Two fingers turn the wheel by their mean vertical movement.
                if fingers == 2 && moved {
                    self.scroll((y - last.1) / 2.0, &mut events);
                }
                self.phase = Phase::Chord { fingers, moved };
            }
            _ => {}
        }
        events
    }

    /// Turns the wheel by whole notches for `pixels` of finger travel,
    /// keeping the remainder.
    fn scroll(&mut self, pixels: f32, events: &mut Vec<Gesture>) {
        self.wheel += pixels / self.points(NOTCH_POINTS);
        let whole = self.wheel.trunc();
        if whole != 0.0 {
            self.wheel -= whole;
            events.push(Gesture::Scroll(whole as i32));
        }
    }

    fn up(&mut self, id: i32, x: f32, y: f32, now: u64) -> Vec<Gesture> {
        let Some(index) = self.pointers.iter().position(|p| p.0 == id) else {
            return Vec::new();
        };
        let (_, origin, _) = self.pointers.remove(index);
        let mut events = Vec::new();
        if matches!(self.phase, Phase::Chord { .. }) {
            // A chord that lost a finger is a tap now, never the radial.
            self.radial_prepare = None;
            self.radial_open = None;
        }
        match self.phase {
            Phase::Dragging if index == 0 => {
                if self.mode == TouchMode::Direct {
                    events.push(Gesture::Point(x, y));
                }
                events.push(Gesture::Release(Button::Left));
                self.phase = Phase::Spent;
            }
            Phase::Scrolling | Phase::Moving if index == 0 => self.phase = Phase::Spent,
            Phase::Radial { fingers, .. } if index < fingers => {
                events.push(Gesture::Radial(RadialInput::Release));
                self.phase = Phase::Spent;
            }
            _ => {}
        }
        if !self.pointers.is_empty() {
            return events;
        }
        self.long_press = None;
        self.pending_moved = false;
        self.tap_drag = false;
        match self.phase {
            Phase::Pending => {
                let point = match self.last_tap {
                    Some((at, last))
                        if now.saturating_sub(at) <= DOUBLE_TAP_MS
                            && (origin.0 - last.0).hypot(origin.1 - last.1)
                                <= self.points(DOUBLE_TAP_POINTS) =>
                    {
                        last
                    }
                    _ => origin,
                };
                self.last_tap = Some((now, point));
                self.click(Some(point), Button::Left, now, &mut events);
            }
            Phase::Chord {
                fingers: 2,
                moved: false,
            } => self.click(Some(origin), Button::Right, now, &mut events),
            Phase::Chord {
                fingers: 3,
                moved: false,
            } => events.push(Gesture::Keyboard),
            _ => {}
        }
        self.phase = Phase::Pending;
        events
    }

    /// Presses a button, at `point` in direct mode, and schedules its release.
    fn click(
        &mut self,
        point: Option<(f32, f32)>,
        button: Button,
        now: u64,
        events: &mut Vec<Gesture>,
    ) {
        self.flush_release(events);
        if let (TouchMode::Direct, Some((x, y))) = (self.mode, point) {
            events.push(Gesture::Point(x, y));
        }
        events.push(Gesture::Press(button));
        self.release = Some((now + CLICK_MS, button));
    }

    /// Releases a click's button early, before anything else presses.
    fn flush_release(&mut self, events: &mut Vec<Gesture>) {
        if let Some((_, button)) = self.release.take() {
            events.push(Gesture::Release(button));
        }
    }

    /// Cancels a single pointer when other pointers remain down (e.g. Android
    /// `FLAG_CANCELED` on `ACTION_POINTER_UP` or per-touch UIKit cancellation),
    /// or resets the whole gesture when the last pointer is cancelled.
    fn cancel(&mut self, id: i32) -> Vec<Gesture> {
        let Some(index) = self.pointers.iter().position(|p| p.0 == id) else {
            return self.cancel_all();
        };
        if self.pointers.len() <= 1 {
            return self.cancel_all();
        }
        self.pointers.remove(index);
        let mut events = Vec::new();
        match self.phase {
            Phase::Dragging | Phase::Scrolling | Phase::Moving => {
                if index == 0 {
                    if self.phase == Phase::Dragging {
                        events.push(Gesture::Release(Button::Left));
                    }
                    self.phase = Phase::Spent;
                }
            }
            Phase::Radial { fingers, .. } => {
                if index < fingers {
                    events.push(Gesture::Radial(RadialInput::Cancel));
                    self.phase = Phase::Spent;
                }
            }
            Phase::Pending | Phase::Chord { .. } => {
                self.long_press = None;
                self.pending_moved = false;
                self.tap_drag = false;
                self.last_tap = None;
                self.phase = Phase::Spent;
            }
            Phase::Spent => {}
        }
        events
    }

    fn cancel_all(&mut self) -> Vec<Gesture> {
        let mut events = Vec::new();
        self.flush_release(&mut events);
        if self.phase == Phase::Dragging {
            events.push(Gesture::Release(Button::Left));
        }
        if matches!(self.phase, Phase::Radial { .. }) {
            events.push(Gesture::Radial(RadialInput::Cancel));
        } else if self.prepared {
            events.push(Gesture::Radial(RadialInput::Unprepare));
        }
        *self = Self {
            mode: self.mode,
            scale: self.scale,
            last_tap: self.last_tap,
            frame: self.frame,
            ..Self::default()
        };
        events
    }
}

/// The Win32 mouse message for a gesture at `at`, a packed client position,
/// with `buttons` the MK_ flags held before it. Returns the flags held after.
pub fn mouse(gesture: Gesture, at: u32, buttons: u32) -> (u32, Option<(u32, u32, u32)>) {
    const MOVE: u32 = 0x200;
    match gesture {
        Gesture::Point(..) | Gesture::Move(..) => (buttons, Some((MOVE, buttons, at))),
        Gesture::Press(button) => {
            let held = buttons | button.flag();
            (held, Some((button.message(true), held, at)))
        }
        Gesture::Release(button) => {
            let held = buttons & !button.flag();
            (held, Some((button.message(false), held, at)))
        }
        Gesture::Scroll(notches) => {
            let delta = notches.saturating_mul(120).clamp(-32768, 32767) as i16 as u16 as u32;
            (buttons, Some((0x20a, delta << 16 | buttons, at)))
        }
        Gesture::Keyboard | Gesture::Haptic | Gesture::Radial(_) => (buttons, None),
    }
}

impl Button {
    /// The button's MK_ flag.
    pub fn flag(self) -> u32 {
        match self {
            Button::Left => 1,
            Button::Right => 2,
            Button::Middle => 0x10,
        }
    }
    /// The WM_ message for pressing or releasing it.
    fn message(self, down: bool) -> u32 {
        let press: u32 = match self {
            Button::Left => 0x201,
            Button::Right => 0x204,
            Button::Middle => 0x207,
        };
        press + u32::from(!down)
    }
}

/// Tracks overlay mouse buttons and touch-gesture buttons separately so a
/// gesture tap or release never drops an overlay button that is still held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ButtonState {
    overlay: u32,
    gesture: u32,
}

impl ButtonState {
    pub fn held(&self) -> u32 {
        self.overlay | self.gesture
    }

    pub fn overlay(&self) -> u32 {
        self.overlay
    }

    pub fn set_overlay(&mut self, flag: u32, down: bool) -> Option<(u32, u32)> {
        let prev_source = self.overlay;
        if down == (prev_source & flag != 0) {
            return None;
        }
        let prev = self.held();
        self.overlay = if down {
            prev_source | flag
        } else {
            prev_source & !flag
        };
        let next = self.held();
        (next != prev).then_some((prev, next))
    }

    pub fn set_gesture(&mut self, flag: u32, down: bool) -> Option<(u32, u32)> {
        let prev = self.held();
        self.gesture = if down {
            self.gesture | flag
        } else {
            self.gesture & !flag
        };
        let next = self.held();
        (next != prev).then_some((prev, next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Button::*;
    use Gesture::{Haptic, Keyboard, Point, Press, Radial, Release, Scroll};
    use TouchAction::*;

    fn direct() -> Gestures {
        Gestures::default()
    }

    fn trackpad() -> Gestures {
        let mut g = Gestures::default();
        g.set_mode(TouchMode::Trackpad);
        g
    }

    // spec: AND-APP-14
    #[test]
    fn a_tap_clicks_and_holds_its_button_briefly() {
        let mut g = direct();
        g.update(1, Down, 2., 3., 0);
        assert!(g.update(1, Move, 2., 12.9, 10).is_empty());
        assert_eq!(
            g.update(1, Up, 2., 12., 300),
            vec![Point(2., 3.), Press(Left)]
        );
        assert_eq!(g.deadline(), Some(400));
        assert!(g.tick(399).is_empty());
        assert_eq!(g.tick(400), vec![Release(Left)]);
        assert_eq!(g.deadline(), None);
    }

    // spec: AND-APP-14
    #[test]
    fn a_second_tap_nearby_clicks_the_same_point() {
        let mut g = direct();
        g.set_scale(3.);
        g.update(1, Down, 100., 100., 0);
        g.update(1, Up, 100., 100., 50);
        g.update(1, Down, 150., 130., 120);
        // The second press releases the first click before pressing again.
        assert_eq!(
            g.update(1, Up, 150., 130., 160),
            vec![Release(Left), Point(100., 100.), Press(Left)]
        );
        // Later, or farther, a tap clicks its own point.
        assert_eq!(g.update(1, Down, 300., 300., 1000), vec![Release(Left)]);
        assert_eq!(
            g.update(1, Up, 300., 300., 1050),
            vec![Point(300., 300.), Press(Left)]
        );
    }

    // spec: AND-APP-14
    #[test]
    fn a_swipe_turns_the_wheel_in_whole_notches() {
        let mut g = direct();
        g.set_scale(2.);
        g.update(1, Down, 0., 0., 0);
        // 20 pixels are within the 10-point slop at two pixels a point.
        assert!(g.update(1, Move, 0., 20., 10).is_empty());
        assert_eq!(g.update(1, Move, 0., 40., 20), vec![Scroll(1)]);
        assert!(g.update(1, Move, 0., 60., 30).is_empty());
        assert_eq!(g.update(1, Move, 0., 140., 40), vec![Scroll(3)]);
        assert_eq!(g.update(1, Move, 0., 0., 50), vec![Scroll(-4)]);
        // The long press no longer fires, and the swipe makes no tap.
        assert!(g.tick(1000).is_empty());
        assert!(g.update(1, Up, 0., 0., 1100).is_empty());
    }

    // spec: AND-APP-14
    #[test]
    fn a_held_finger_drags_without_moving_first() {
        let mut g = direct();
        g.update(1, Down, 5., 5., 0);
        assert!(g.update(1, Move, 12., 5., 200).is_empty());
        assert_eq!(g.deadline(), Some(LONG_PRESS_MS));
        assert_eq!(
            g.tick(LONG_PRESS_MS),
            vec![Point(5., 5.), Press(Left), Haptic]
        );
        assert_eq!(g.update(1, Move, 40., 5., 700), vec![Point(40., 5.)]);
        // A second finger leaves the drag alone, even if individually cancelled.
        assert!(g.update(2, Down, 50., 50., 710).is_empty());
        assert!(g.update(2, Cancel, 50., 50., 720).is_empty());
        assert_eq!(g.update(1, Move, 45., 5., 740), vec![Point(45., 5.)]);
        assert_eq!(
            g.update(1, Up, 41., 6., 800),
            vec![Point(41., 6.), Release(Left)]
        );
        // Cancelling the primary finger while another stays down releases Left
        // and ignores remaining fingers until all lift.
        g.update(1, Down, 0., 0., 1000);
        g.tick(1000 + LONG_PRESS_MS);
        assert!(g.update(2, Down, 50., 50., 1400).is_empty());
        assert_eq!(g.update(1, Cancel, 0., 0., 1410), vec![Release(Left)]);
        assert!(g.update(2, Move, 60., 50., 1420).is_empty());
        assert!(g.update(2, Up, 60., 50., 1430).is_empty());
        // Cancelling a second finger in a chord aborts the right-click.
        g.update(1, Down, 10., 10., 2000);
        g.update(2, Down, 40., 10., 2010);
        assert!(g.update(2, Cancel, 40., 10., 2020).is_empty());
        assert!(g.update(1, Up, 10., 10., 2030).is_empty());
        // Cancelling the sole finger during a drag releases Left.
        g.update(1, Down, 0., 0., 3000);
        g.tick(3000 + LONG_PRESS_MS);
        assert_eq!(g.update(1, Cancel, 0., 0., 3700), vec![Release(Left)]);
    }

    // spec: AND-APP-14
    #[test]
    fn a_horizontal_swipe_in_direct_mode_neither_scrolls_nor_clicks() {
        let mut g = direct();
        g.update(1, Down, 50., 50., 0);
        assert!(g.update(1, Move, 90., 55., 20).is_empty());
        // Later vertical travel stays ignored once spent, and lift does not click.
        assert!(g.update(1, Move, 90., 120., 40).is_empty());
        assert!(g.tick(1000).is_empty());
        assert!(g.update(1, Up, 90., 120., 1100).is_empty());
    }

    // spec: AND-APP-14
    #[test]
    fn multi_finger_taps_click_right_or_ask_for_the_keyboard() {
        for mut g in [direct(), trackpad()] {
            g.update(1, Down, 4., 4., 0);
            g.update(2, Down, 40., 4., 30);
            assert!(g.update(1, Up, 4., 4., 100).is_empty());
            let right = g.update(2, Up, 40., 4., 110);
            assert_eq!(right.last(), Some(&Press(Right)));
            assert_eq!(g.tick(210), vec![Release(Right)]);
            g.update(1, Down, 0., 0., 300);
            g.update(2, Down, 10., 0., 310);
            g.update(3, Down, 20., 0., 320);
            g.update(3, Up, 20., 0., 400);
            g.update(1, Up, 0., 0., 401);
            assert_eq!(g.update(2, Up, 10., 0., 402), vec![Keyboard]);
            // Two fingers that travel turn the wheel and make no tap.
            g.update(1, Down, 0., 0., 500);
            g.update(2, Down, 10., 0., 510);
            assert_eq!(g.update(2, Move, 10., 40., 520), vec![Scroll(1)]);
            g.update(1, Up, 0., 0., 530);
            assert!(g.update(2, Up, 10., 40., 540).is_empty());
            assert!(g.tick(5000).is_empty());
        }
    }

    // spec: AND-APP-14
    #[test]
    fn trackpad_fingers_move_the_cursor_tap_and_drag() {
        let mut g = trackpad();
        g.update(1, Down, 0., 0., 0);
        // Micro-jitter within the deadzone does not drift the cursor.
        assert!(g.update(1, Move, 2., 0., 1).is_empty());
        // Fine movement past the deadzone tracks smoothly and still taps within slop.
        assert_eq!(g.update(1, Move, 5., 0., 2), vec![Gesture::Move(3., 0.)]);
        assert_eq!(g.update(1, Up, 5., 0., 100), vec![Press(Left)]);
        assert_eq!(g.tick(200), vec![Release(Left)]);
        g.update(1, Down, 0., 0., 1000);
        assert_eq!(
            g.update(1, Move, 20., 0., 1010),
            vec![Gesture::Move(20., 0.)]
        );
        assert!(g.tick(2000).is_empty());
        assert!(g.update(1, Up, 20., 0., 2010).is_empty());
        g.update(1, Down, 0., 0., 3000);
        assert_eq!(g.tick(3000 + LONG_PRESS_MS), vec![Press(Left), Haptic]);
        assert_eq!(
            g.update(1, Move, 0., 30., 3700),
            vec![Gesture::Move(0., 30.)]
        );
        assert_eq!(g.update(1, Up, 0., 30., 3800), vec![Release(Left)]);
    }

    // spec: AND-APP-14
    #[test]
    fn trackpad_double_tap_drags_and_keeps_double_clicks() {
        let mut g = trackpad();
        // Tap then immediately slide while first tap's click hold is still active:
        // keeps Left held seamlessly without releasing in between.
        g.update(1, Down, 10., 10., 0);
        assert_eq!(g.update(1, Up, 10., 10., 40), vec![Press(Left)]);
        assert!(g.update(1, Down, 14., 10., 100).is_empty());
        assert!(g.update(1, Move, 18., 10., 110).is_empty());
        assert_eq!(
            g.update(1, Move, 30., 10., 120),
            vec![Gesture::Move(16., 0.)]
        );
        // First tap's 100 ms release timer was cancelled so Left stays held.
        assert!(g.tick(200).is_empty());
        assert_eq!(
            g.update(1, Move, 45., 10., 220),
            vec![Gesture::Move(15., 0.)]
        );
        assert_eq!(g.update(1, Up, 45., 10., 250), vec![Release(Left)]);

        // Tap, let click release expire, then touch down within DOUBLE_TAP_MS and slide:
        // presses Left freshly and drags.
        g.update(1, Down, 10., 10., 1000);
        assert_eq!(g.update(1, Up, 10., 10., 1040), vec![Press(Left)]);
        assert_eq!(g.tick(1140), vec![Release(Left)]);
        assert!(g.update(1, Down, 12., 10., 1200).is_empty());
        assert_eq!(
            g.update(1, Move, 32., 10., 1230),
            vec![Press(Left), Gesture::Move(20., 0.)]
        );
        assert_eq!(g.update(1, Up, 32., 10., 1300), vec![Release(Left)]);

        // Two quick taps without sliding still double-click cleanly.
        g.update(1, Down, 10., 10., 2000);
        assert_eq!(g.update(1, Up, 10., 10., 2040), vec![Press(Left)]);
        assert!(g.update(1, Down, 12., 10., 2100).is_empty());
        assert_eq!(
            g.update(1, Up, 12., 10., 2130),
            vec![Release(Left), Press(Left)]
        );
        assert_eq!(g.tick(2230), vec![Release(Left)]);

        // Switching modes or performing a cursor swipe clears last_tap so
        // the next slide does not unexpectedly engage tap-drag.
        let mut d = direct();
        d.update(1, Down, 10., 10., 0);
        d.update(1, Up, 10., 10., 40);
        d.set_mode(TouchMode::Trackpad);
        assert!(d.update(1, Down, 10., 10., 100).is_empty());
        assert_eq!(
            d.update(1, Move, 30., 10., 120),
            vec![Gesture::Move(20., 0.)]
        );
        assert!(d.update(1, Up, 30., 10., 150).is_empty());
    }

    // spec: AND-APP-14
    #[test]
    fn overlay_and_gesture_buttons_do_not_clobber_each_other() {
        let mut buttons = ButtonState::default();
        assert_eq!(buttons.set_overlay(1, true), Some((0, 1)));
        // A gesture press/release while overlay Left is held emits no redundant down/up.
        assert_eq!(buttons.set_gesture(1, true), None);
        assert_eq!(buttons.set_gesture(1, false), None);
        assert_eq!(buttons.held(), 1);
        assert_eq!(buttons.set_overlay(1, false), Some((1, 0)));
        assert_eq!(buttons.held(), 0);
    }

    // spec: AND-APP-14
    #[test]
    fn mouse_messages_track_the_buttons() {
        assert_eq!(mouse(Point(0., 0.), 7, 0), (0, Some((0x200, 0, 7))));
        assert_eq!(mouse(Press(Left), 7, 2), (3, Some((0x201, 3, 7))));
        assert_eq!(mouse(Release(Right), 7, 3), (1, Some((0x205, 1, 7))));
        assert_eq!(mouse(Scroll(-1), 7, 0), (0, Some((0x20a, 0xff88_0000, 7))));
        assert_eq!(mouse(Keyboard, 7, 0), (0, None));
        let mut g = direct();
        g.update(1, Down, 0., 0., 0);
        assert!(g.update(99, Up, 0., 0., 1).is_empty());
        assert!(g.update(1, Cancel, 0., 0., 2).is_empty());
        assert!(g.tick(5000).is_empty());
    }

    // spec: AND-APP-14
    #[test]
    fn two_resting_fingers_open_the_radial_and_aim_it() {
        let mut g = direct();
        g.set_scale(2.);
        g.update(1, Down, 100., 100., 0);
        assert!(g.update(2, Down, 140., 100., 20).is_empty());
        assert_eq!(g.deadline(), Some(20 + RADIAL_PREPARE_MS));
        assert_eq!(
            g.tick(20 + RADIAL_PREPARE_MS),
            vec![Radial(RadialInput::Prepare)]
        );
        assert_eq!(
            g.tick(20 + RADIAL_MS),
            vec![Radial(RadialInput::Open), Haptic]
        );
        // The mean point of both fingers aims, in points.
        assert_eq!(
            g.update(1, Move, 100., 140., 600),
            vec![Radial(RadialInput::Aim { x: 0., y: 10. })]
        );
        // A third finger neither aims nor ends the radial.
        assert!(g.update(3, Down, 300., 300., 610).is_empty());
        assert!(g.update(3, Move, 330., 300., 620).is_empty());
        assert!(g.update(3, Up, 330., 300., 630).is_empty());
        // Lifting a finger chooses; the other lifts with no click.
        assert_eq!(
            g.update(2, Up, 140., 100., 700),
            vec![Radial(RadialInput::Release)]
        );
        assert!(g.update(1, Up, 100., 140., 710).is_empty());
        assert!(g.tick(5000).is_empty());
    }

    // spec: AND-APP-14
    #[test]
    fn two_fingers_that_lift_or_move_before_the_radial_stay_a_tap_or_scroll() {
        let mut g = direct();
        // Lifting at 200 ms clicks right, with nothing to unprepare.
        g.update(1, Down, 0., 0., 0);
        g.update(2, Down, 20., 0., 0);
        g.update(1, Up, 0., 0., 200);
        assert_eq!(g.update(2, Up, 20., 0., 210).last(), Some(&Press(Right)));
        g.tick(1000);
        // Lifting after the overlay woke lets it hide again, then clicks right.
        g.update(1, Down, 0., 0., 2000);
        g.update(2, Down, 20., 0., 2000);
        g.tick(2000 + RADIAL_PREPARE_MS);
        assert_eq!(
            g.update(1, Up, 0., 0., 2400),
            vec![Radial(RadialInput::Unprepare)]
        );
        // The finger left behind cannot open the radial on its own.
        assert!(g.tick(2000 + RADIAL_MS).is_empty());
        assert_eq!(g.update(2, Up, 20., 0., 2600).last(), Some(&Press(Right)));
        g.tick(3000);
        // Moving fingers turn the wheel instead.
        g.update(1, Down, 0., 0., 4000);
        g.update(2, Down, 20., 0., 4000);
        g.tick(4000 + RADIAL_PREPARE_MS);
        assert_eq!(
            g.update(2, Move, 20., 40., 4400),
            vec![Scroll(1), Radial(RadialInput::Unprepare)]
        );
        assert!(g.tick(4000 + RADIAL_MS).is_empty());
        // So does a third finger: it asks for the keyboard.
        g.update(1, Up, 0., 0., 4600);
        g.update(2, Up, 20., 40., 4600);
        g.update(1, Down, 0., 0., 5000);
        g.update(2, Down, 20., 0., 5000);
        g.update(3, Down, 40., 0., 5100);
        assert!(g.tick(5000 + RADIAL_MS).is_empty());
    }

    // spec: AND-APP-14
    #[test]
    fn a_long_press_in_the_letterbox_opens_the_radial() {
        let mut g = direct();
        g.set_frame([100., 0., 600., 400.]);
        // The overlay wakes as the finger lands beside the game.
        assert_eq!(
            g.update(1, Down, 50., 200., 0),
            vec![Radial(RadialInput::Prepare)]
        );
        assert_eq!(
            g.tick(LONG_PRESS_MS),
            vec![Radial(RadialInput::Open), Haptic]
        );
        assert_eq!(
            g.update(1, Move, 50., 170., 400),
            vec![Radial(RadialInput::Aim { x: 0., y: -30. })]
        );
        assert_eq!(
            g.update(1, Up, 50., 170., 500),
            vec![Radial(RadialInput::Release)]
        );
        // A tap there still clicks, and lets the overlay hide.
        g.update(1, Down, 50., 200., 1000);
        assert_eq!(
            g.update(1, Up, 50., 200., 1100),
            vec![
                Point(50., 200.),
                Press(Left),
                Radial(RadialInput::Unprepare)
            ]
        );
        g.tick(2000);
        // On the game, a long press still drags.
        assert!(g.update(1, Down, 300., 200., 3000).is_empty());
        assert_eq!(
            g.tick(3000 + LONG_PRESS_MS),
            vec![Point(300., 200.), Press(Left), Haptic]
        );
    }

    // spec: AND-APP-14
    #[test]
    fn cancelling_or_pausing_ends_the_radial() {
        let mut g = direct();
        g.update(1, Down, 0., 0., 0);
        g.update(2, Down, 20., 0., 0);
        g.tick(RADIAL_MS);
        assert_eq!(
            g.update(1, Cancel, 0., 0., 600),
            vec![Radial(RadialInput::Cancel)]
        );
        assert!(g.update(2, Up, 20., 0., 700).is_empty());
        g.update(1, Down, 0., 0., 1000);
        g.update(2, Down, 20., 0., 1000);
        g.tick(1000 + RADIAL_MS);
        assert_eq!(
            g.set_mode(TouchMode::Direct),
            vec![Radial(RadialInput::Cancel)]
        );
    }
}
