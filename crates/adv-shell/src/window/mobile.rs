use super::{Event, WakeEvent};
#[cfg(target_os = "android")]
use std::ptr::NonNull;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Instant,
};
#[cfg(target_os = "android")]
#[path = "android/input.rs"]
mod input;
#[cfg(target_os = "ios")]
#[path = "ios.rs"]
mod input;
#[cfg(target_os = "ios")]
pub use input::GameContainer;
pub use input::TouchAction;
#[cfg(target_os = "android")]
type SurfaceSink = Box<dyn Fn(Option<NonNull<ndk_sys::ANativeWindow>>) -> Result<(), String>>;
use crate::mobile::{
    ButtonState, CursorStyle, Gesture, Gestures, HeldKeys, KeyOwner, Mouse, MouseButtons, Pen,
    PenButtons, PenOutput, PenTool, TouchMode, WheelTurn,
};

use crate::radial::RadialInput;

/// The pointer id the pen's tip takes in [`crate::mobile::CtrlLock`].
const PEN_POINTER: i32 = i32::MIN;
/// The pointer id a mouse takes there.
const MOUSE_POINTER: i32 = i32::MIN + 1;

/// What the game view tells its host.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewEvent {
    /// The screen layout changed (AND-APP-16).
    Layout(crate::mobile::Layout),
    /// A three-finger tap asked for the keyboard.
    Keyboard,
    /// A long-press drag latched or the radial opened, and asks for a light
    /// tactile tick.
    Haptic,
    /// The fingers summon, aim or dismiss the quick radial.
    Radial(crate::radial::RadialInput),
    /// A touch or a pause let go of the overlay's locked Ctrl.
    CtrlUnlocked,
    /// Apple Pencil was double-tapped or squeezed; `at` is where it hovers,
    /// in points from the presented frame's top-left, when known.
    PenShortcut {
        squeeze: bool,
        at: Option<(f32, f32)>,
    },
    /// Where the host draws the trackpad or pen cursor, in view pixels, and
    /// how; None hides it. iOS draws it in the game view itself.
    Cursor(Option<(f32, f32)>, CursorStyle),
    /// The guest's dialogs changed; the overlay draws them and answers
    /// through `Session::dialog_event`, as the macOS projection does.
    Dialogs(adv_runtime::DialogSet),
    /// The guest's menu bar or tracked popup changed; the overlay lists it
    /// and answers through `Session::menu_event`.
    Menu(adv_runtime::MenuBar),
    /// The guest asked to open a web or mail address.
    OpenLink(String),
}

/// Trackpad cursor travel per finger travel.
const TRACKPAD_GAIN: f32 = 1.25;
/// Receives what the game view reports to the host.
type Listener = Box<dyn Fn(ViewEvent)>;
pub struct GameView {
    #[cfg(target_os = "android")]
    window: Cell<Option<NonNull<ndk_sys::ANativeWindow>>>,
    #[cfg(target_os = "ios")]
    pub(super) host: RefCell<Option<objc2::rc::Retained<input::HostView>>>,
    /// The display-link or Choreographer vsync grid for guest pacing (PROC-CLOCK-4).
    pub(crate) vsync: Arc<adv_sync::vsync::Vsync>,
    /// Shared rational 60 Hz cadence origin synchronized with `HostPacer` (HOST-SES-8).
    #[cfg(target_os = "android")]
    pub(crate) cadence_origin: crate::frame_pacer::CadenceOrigin,
    client: Cell<(u32, u32)>,
    canvas: Cell<(u32, u32)>,

    placement: Cell<Option<crate::display::Placement>>,
    pointer: RefCell<crate::window::Pointer>,
    pub(crate) scaling: Cell<crate::Scaling>,
    events: RefCell<Vec<Event>>,
    wake: RefCell<Option<WakeEvent>>,
    #[cfg(target_os = "android")]
    surface_sink: RefCell<Option<SurfaceSink>>,
    error: RefCell<Option<String>>,
    gestures: RefCell<Gestures>,
    /// The stylus, a precise mouse apart from the finger gestures.
    pen: RefCell<Pen>,
    /// How the pen's cursor shows while it hovers; None out of range.
    pen_cursor: Cell<Option<CursorStyle>>,
    mouse: RefCell<Mouse>,
    /// A mouse moved last. The system draws its pointer, so no other shows.
    system_pointer: Cell<bool>,
    /// Fingers taken for a palm, ignored until they lift.
    palms: RefCell<Vec<i32>>,
    /// View pixels per point.
    touch_scale: Cell<f32>,
    mode: Cell<TouchMode>,
    /// The mouse position in canvas pixels: the last touch in direct mode,
    /// the cursor in trackpad mode.
    cursor: Cell<(f32, f32)>,
    /// True while a gamepad stick moved the cursor, so it renders even in direct touch mode.
    gamepad_cursor: Cell<bool>,
    /// MK_ flags of buttons held via overlay buttons and touch gestures.
    buttons: Cell<ButtonState>,
    listener: RefCell<Option<Listener>>,
    /// The dialogs last sent to the listener.
    dialogs: RefCell<adv_runtime::DialogSet>,
    menu: RefCell<adv_runtime::MenuBar>,
    /// Where the host placed the surface, as a layout whose game is that
    /// area, with the points-to-pixels scale (AND-APP-16).
    #[cfg(target_os = "android")]
    screen: RefCell<Option<(crate::mobile::Layout, f64)>>,
    #[cfg(target_os = "android")]
    reported: RefCell<Option<crate::mobile::Layout>>,
    created: Instant,
    active: Cell<bool>,
    paused: Cell<bool>,
    toggle_control: Cell<bool>,
    control: Cell<bool>,
    /// The overlay locked Ctrl down ([`GameView::set_ctrl_lock`]).
    ctrl_lock: RefCell<crate::mobile::CtrlLock>,
    physical_keys: RefCell<HeldKeys>,
    keys: RefCell<Arc<adv_sync::input::KeyState>>,
    pub(crate) frame_clock: Cell<bool>,
    pub(crate) period: Cell<i64>,
}
impl GameView {
    pub fn new(width: u32, height: u32) -> Result<Rc<Self>, String> {
        #[cfg(target_os = "android")]
        let main = unsafe { libc::gettid() } == unsafe { libc::getpid() };
        #[cfg(target_os = "ios")]
        let main = objc2::MainThreadMarker::new().is_some();
        if !main {
            return Err("the game view must run on the main thread".into());
        }
        let view = Rc::new(Self {
            #[cfg(target_os = "android")]
            window: Cell::new(None),
            #[cfg(target_os = "ios")]
            host: RefCell::new(None),
            vsync: Arc::default(),
            #[cfg(target_os = "android")]
            cadence_origin: crate::frame_pacer::CadenceOrigin::default(),
            client: Cell::new((width, height)),
            canvas: Cell::new((width.max(1), height.max(1))),

            placement: Cell::new(None),
            pointer: Default::default(),
            scaling: Cell::new(crate::Scaling::Fit),
            events: RefCell::new(Vec::new()),
            wake: RefCell::new(None),
            #[cfg(target_os = "android")]
            surface_sink: RefCell::new(None),
            error: RefCell::new(None),
            gestures: RefCell::new(Gestures::default()),
            pen: RefCell::default(),
            pen_cursor: Cell::new(None),
            mouse: RefCell::default(),
            system_pointer: Cell::new(false),
            palms: RefCell::default(),
            touch_scale: Cell::new(1.0),
            mode: Cell::new(TouchMode::Direct),
            cursor: Cell::new((0.0, 0.0)),
            gamepad_cursor: Cell::new(false),
            buttons: Cell::new(ButtonState::default()),
            listener: RefCell::new(None),
            dialogs: RefCell::default(),
            menu: RefCell::default(),
            #[cfg(target_os = "android")]
            screen: RefCell::new(None),
            #[cfg(target_os = "android")]
            reported: RefCell::new(None),
            created: Instant::now(),
            active: Cell::new(true),
            paused: Cell::new(false),
            toggle_control: Cell::new(false),
            control: Cell::new(false),
            ctrl_lock: RefCell::default(),
            physical_keys: RefCell::default(),
            keys: RefCell::new(Arc::default()),
            frame_clock: Cell::new(false),
            period: Cell::new(0),
        });
        #[cfg(target_os = "ios")]
        {
            let host = input::HostView::new(Rc::downgrade(&view))?;
            *view.host.borrow_mut() = Some(host);
        }
        Ok(view)
    }
    /// The `UIView` for the host to insert below its webview; it stays valid
    /// while this game view lives.
    #[cfg(target_os = "ios")]
    pub fn ui_view(&self) -> *mut std::ffi::c_void {
        self.host
            .borrow()
            .as_ref()
            .map_or(std::ptr::null_mut(), |host| {
                objc2::rc::Retained::as_ptr(host).cast_mut().cast()
            })
    }

    pub(crate) fn place(&self, placement: Option<crate::display::Placement>) {
        self.placement.set(placement);
        #[cfg(target_os = "android")]
        self.report_layout();
        #[cfg(target_os = "ios")]
        if let Some(host) = self.host.borrow().as_ref() {
            host.placed();
        }
    }
    /// The guest window layers presented over the frame.
    pub(crate) fn place_windows(&self, layers: Arc<[crate::display::WindowLayer]>) {
        self.pointer.borrow_mut().set_layers(layers);
    }
    /// The presented frame's rectangle in view pixels.
    pub(crate) fn frame_rectangle(&self) -> [f64; 4] {
        if let Some(p) = self.placement.get() {
            return p.rectangle.map(f64::from);
        }
        let (width, height) = self.client.get();
        self.scaling
            .get()
            .rectangle((f64::from(width), f64::from(height)), self.canvas.get())
    }
    /// The host view's layout: its drawable size in pixels.
    #[cfg(target_os = "ios")]
    pub(crate) fn resized(&self, width: u32, height: u32) {
        if self.client.replace((width, height)) != (width, height) {
            self.push(Event::Repaint);
        }
    }
    /// # Safety
    /// The host must keep the native window valid until it calls this with None.
    #[cfg(target_os = "android")]
    pub unsafe fn set_window(
        &self,
        window: Option<NonNull<ndk_sys::ANativeWindow>>,
        width: u32,
        height: u32,
    ) {
        if let Some(window) = window {
            unsafe {
                ndk_sys::ANativeWindow_acquire(window.as_ptr());
            }
        }
        if let Some(sink) = self.surface_sink.borrow().as_ref()
            && let Err(error) = sink(window)
        {
            *self.error.borrow_mut() = Some(error);
        }
        if let Some(old) = self.window.replace(window) {
            unsafe {
                ndk_sys::ANativeWindow_release(old.as_ptr());
            }
        }
        self.client.set((width, height));

        self.push(Event::Repaint);
        self.report_layout();
    }
    /// Where the host placed the surface: `screen.game` is the surface's
    /// area in the host view's points, `scale` its pixels per point.
    #[cfg(target_os = "android")]
    pub fn set_screen(&self, screen: crate::mobile::Layout, scale: f64) {
        *self.screen.borrow_mut() = Some((screen, scale));
        self.set_touch_scale(scale as f32);
        self.report_layout();
    }
    /// Tells the host where the frame and the screen's obstructions are,
    /// when that changed (AND-APP-16).
    #[cfg(target_os = "android")]
    fn report_layout(&self) {
        let Some((screen, scale)) = self.screen.borrow().clone() else {
            return;
        };
        let [x, y, width, height] = self.frame_rectangle();
        let layout = crate::mobile::Layout {
            game: crate::mobile::Rect {
                x: screen.game.x + x / scale,
                y: screen.game.y + y / scale,
                width: width / scale,
                height: height / scale,
            },
            ..screen
        };
        if self.reported.borrow().as_ref() != Some(&layout) {
            *self.reported.borrow_mut() = Some(layout.clone());
            self.notify(ViewEvent::Layout(layout));
        }
    }
    /// Receives the host's view events: layout, keyboard requests and, on
    /// Android, the trackpad cursor.
    pub fn set_listener(&self, listener: Listener) {
        *self.listener.borrow_mut() = Some(listener);
    }
    pub(crate) fn notify(&self, event: ViewEvent) {
        if let Some(listener) = self.listener.borrow().as_ref() {
            listener(event);
        }
    }
    /// A finger touched, moved or lifted; `radius` is its contact's major
    /// radius in points, or zero when unknown.
    pub fn touch(&self, pointer: i32, action: TouchAction, x: f32, y: f32, radius: f32) {
        if self.paused.get() || self.palm(pointer, action, radius) || self.swallow(pointer, action)
        {
            return;
        }
        let had_pointer = self.system_pointer.replace(false);
        if (self.mode.get() == TouchMode::Direct && self.gamepad_cursor.replace(false))
            || had_pointer
        {
            self.show_cursor();
        }
        let now = self.now();
        let before_deadline = self.gestures.borrow().deadline();
        let before_events = self.events.borrow().len();
        let frame = self.frame_rectangle().map(|v| v as f32);
        let gestures = {
            let mut gestures = self.gestures.borrow_mut();
            gestures.set_frame(frame);
            gestures.update(pointer, action, x, y, now)
        };
        for gesture in gestures {
            self.gesture(gesture);
        }
        // Arm the main-loop timer when a touch schedules a gesture deadline
        // (e.g. long press on TouchAction::Down) without emitting an event.
        let after_deadline = self.gestures.borrow().deadline();
        if self.events.borrow().len() == before_events
            && after_deadline.is_some()
            && after_deadline != before_deadline
        {
            self.signal_wake();
        }
    }
    /// Whether a finger is a palm: one landing while the pen's tip touches,
    /// or a wide one just after the pen was seen ([`Pen::palm`]). It is
    /// ignored until it lifts.
    fn palm(&self, pointer: i32, action: TouchAction, radius: f32) -> bool {
        let mut palms = self.palms.borrow_mut();
        match action {
            TouchAction::Down if self.pen.borrow().palm(radius, self.now()) => {
                palms.push(pointer);
                true
            }
            _ if palms.contains(&pointer) => {
                if matches!(action, TouchAction::Up | TouchAction::Cancel) {
                    palms.retain(|&p| p != pointer);
                }
                true
            }
            _ => false,
        }
    }

    /// The pen moved in hover range without touching (AND-APP-14).
    pub fn pen_hover(&self, x: f32, y: f32, buttons: PenButtons) {
        if !self.paused.get() {
            let out = self.pen.borrow_mut().hover(x, y, buttons, self.now());
            self.pen_outputs(out);
        }
    }

    /// The pen left hover range.
    pub fn pen_hover_exit(&self) {
        if !self.paused.get() {
            let out = self.pen.borrow_mut().hover_exit(self.now());
            self.pen_outputs(out);
        }
    }

    /// The pen's tip or eraser touched, moved on or lifted from the screen.
    pub fn pen_touch(
        &self,
        action: TouchAction,
        x: f32,
        y: f32,
        tool: PenTool,
        buttons: PenButtons,
    ) {
        if self.paused.get() || self.swallow(PEN_POINTER, action) {
            return;
        }
        let now = self.now();
        if matches!(action, TouchAction::Down) {
            // A hand already resting on the screen is a palm now.
            let ended = self.gestures.borrow_mut().set_mode(self.mode.get());
            for gesture in ended {
                self.gesture(gesture);
            }
        }
        let out = {
            let mut pen = self.pen.borrow_mut();
            match action {
                TouchAction::Down => pen.down(x, y, tool, buttons, now),
                TouchAction::Move => pen.moved(x, y, buttons, now),
                TouchAction::Up => pen.up(now),
                TouchAction::Cancel => pen.cancel(now),
            }
        };
        self.pen_outputs(out);
    }

    /// The pen's barrel buttons changed apart from motion.
    pub fn pen_buttons(&self, buttons: PenButtons) {
        if !self.paused.get() {
            let out = self.pen.borrow_mut().set_buttons(buttons, self.now());
            self.pen_outputs(out);
        }
    }

    /// A mouse or trackpad pointer moved to a point in view pixels, or
    /// pressed or let go of a button there (AND-APP-14).
    pub fn mouse_pointer(&self, x: f32, y: f32, buttons: MouseButtons) {
        if self.paused.get() {
            return;
        }
        let held = self.mouse.borrow().held().any();
        let action = match (held, buttons.any()) {
            (false, false) => None,
            (false, true) => Some(TouchAction::Down),
            (true, true) => Some(TouchAction::Move),
            (true, false) => Some(TouchAction::Up),
        };
        let swallowed = action.is_some_and(|action| self.swallow(MOUSE_POINTER, action));
        self.gamepad_cursor.set(false);
        if !self.system_pointer.replace(true) {
            self.show_cursor();
        }
        let gestures = self.mouse.borrow_mut().update(x, y, buttons, swallowed);
        for gesture in gestures {
            self.gesture(gesture);
        }
    }

    /// A mouse wheel or trackpad scrolled over the game.
    pub fn mouse_wheel(&self, turn: WheelTurn) {
        if self.paused.get() {
            return;
        }
        let gesture = self.mouse.borrow_mut().wheel(turn);
        if let Some(gesture) = gesture {
            self.gesture(gesture);
        }
    }

    /// The host window lost focus, perhaps to a panel the pen's side button
    /// summoned: that press clicks nothing.
    pub fn focus_lost(&self) {
        let out = self.pen.borrow_mut().focus_lost(self.now());
        self.pen_outputs(out);
    }

    /// Apple Pencil was double-tapped or squeezed, hovering at a point in
    /// view pixels when the system knows. The mouse moves there first while
    /// running, so a right click lands under the Pencil; the overlay decides
    /// the action (and while paused only a shortcut bound to the menu runs).
    pub fn pen_shortcut(&self, squeeze: bool, at: Option<(f32, f32)>) {
        if !self.paused.get()
            && let Some((x, y)) = at
        {
            self.gesture(Gesture::Point(x, y));
        }
        let at = at.map(|point| self.frame_points(point));
        self.notify(ViewEvent::PenShortcut { squeeze, at });
    }

    /// Plays the pen's own haptic, where it has one (Apple Pencil Pro): a
    /// light one as a radial choice moves, a firmer one as it completes.
    pub fn pen_feedback(&self, completed: bool) {
        #[cfg(target_os = "ios")]
        if let Some(host) = self.host.borrow().as_ref() {
            host.pencil_feedback(completed);
        }
        #[cfg(not(target_os = "ios"))]
        let _ = completed;
    }

    /// A point in view pixels as points from the presented frame's top-left.
    fn frame_points(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let [left, top, ..] = self.frame_rectangle();
        let scale = self.touch_scale.get().max(f32::EPSILON);
        ((x - left as f32) / scale, (y - top as f32) / scale)
    }

    /// The overlay closed the quick radial.
    pub fn radial_closed(&self) {
        self.pen.borrow_mut().radial_closed();
    }

    fn pen_outputs(&self, out: Vec<PenOutput>) {
        let before = self.events.borrow().len();
        for output in out {
            match output {
                PenOutput::Mouse(gesture) => {
                    let point = matches!(gesture, Gesture::Point(..));
                    let had_pad_cursor = point && self.gamepad_cursor.replace(false);
                    self.gesture(gesture);
                    // The drawn cursor follows a hovering pen; a pen taking
                    // over from a controller hides the controller's.
                    if had_pad_cursor || (point && self.pen_cursor.get().is_some()) {
                        self.show_cursor();
                    }
                }
                PenOutput::Cursor(style) => {
                    self.pen_cursor.set(style);
                    self.show_cursor();
                }
                PenOutput::Prepare => self.notify(ViewEvent::Radial(RadialInput::Prepare)),
                PenOutput::Unprepare => self.notify(ViewEvent::Radial(RadialInput::Unprepare)),
                PenOutput::OpenRadial(x, y) => {
                    let (x, y) = self.frame_points((x, y));
                    self.notify(ViewEvent::Radial(RadialInput::OpenAt { x, y }));
                }
                PenOutput::CloseRadial => self.notify(ViewEvent::Radial(RadialInput::Cancel)),
                PenOutput::Haptic => self.notify(ViewEvent::Haptic),
            }
        }
        // A pen timer armed without an event still needs the loop awake.
        if self.events.borrow().len() == before && self.pen.borrow().deadline().is_some() {
            self.signal_wake();
        }
    }

    /// Locks Ctrl down for the overlay, which a visual novel reads as skip,
    /// or lets it go. The next touch on the game lets it go instead of
    /// reaching the game, so stopping a skip never clicks (AND-APP-14).
    pub fn set_ctrl_lock(&self, locked: bool) {
        if !self.paused.get() && self.ctrl_lock.borrow_mut().set(locked) {
            self.overlay_key(0x11, locked);
        }
    }

    /// Whether the locked Ctrl takes a touch event ([`crate::mobile::CtrlLock`]).
    fn swallow(&self, pointer: i32, action: TouchAction) -> bool {
        use crate::mobile::CtrlLockTouch;
        let touch = self.ctrl_lock.borrow_mut().touch(pointer, action);
        if touch == CtrlLockTouch::Unlock {
            self.overlay_key(0x11, false);
            self.notify(ViewEvent::CtrlUnlocked);
        }
        touch != CtrlLockTouch::Pass
    }

    /// View pixels per point, for the gesture distances.
    pub(crate) fn set_touch_scale(&self, scale: f32) {
        self.touch_scale.set(scale);
        self.gestures.borrow_mut().set_scale(scale);
    }
    fn now(&self) -> u64 {
        self.created.elapsed().as_millis() as u64
    }
    /// Fires the gesture timers that are due: long presses and the end of
    /// a click's hold.
    fn poll_gestures(&self) {
        if self.paused.get() {
            return;
        }
        let gestures = self.gestures.borrow_mut().tick(self.now());
        for gesture in gestures {
            self.gesture(gesture);
        }
        let out = self.pen.borrow_mut().tick(self.now());
        self.pen_outputs(out);
    }
    /// When a gesture timer next needs `take_events`.
    pub(crate) fn input_deadline(&self) -> Option<Instant> {
        let at = [
            self.gestures.borrow().deadline(),
            self.pen.borrow().deadline(),
        ]
        .into_iter()
        .flatten()
        .min()?;
        Some(self.created + std::time::Duration::from_millis(at))
    }
    /// Switches between direct touch and the trackpad cursor (AND-APP-14).
    pub fn set_touch_mode(&self, mode: TouchMode) {
        let ended = self.gestures.borrow_mut().set_mode(mode);
        for gesture in ended {
            self.gesture(gesture);
        }
        self.release_buttons();
        self.gamepad_cursor.set(false);
        if self.mode.replace(mode) != mode && mode == TouchMode::Trackpad {
            let (width, height) = self.canvas.get();
            self.cursor.set((width as f32 / 2.0, height as f32 / 2.0));
        }
        self.show_cursor();
    }
    /// Presses or releases a mouse button at the mouse position, for the
    /// overlay's buttons; dragging moves with it held.
    pub fn mouse_button(&self, right: bool, down: bool) {
        self.mouse_button_code(if right { 1 } else { 0 }, down);
    }
    /// Presses or releases left (`0`), right (`1`) or middle (`2`) at the mouse position.
    pub fn mouse_button_code(&self, button: u8, down: bool) {
        if self.paused.get() {
            return;
        }
        let (flag, message) = match (button, down) {
            (0, true) => (1, 0x201),
            (0, false) => (1, 0x202),
            (1, true) => (2, 0x204),
            (1, false) => (2, 0x205),
            (2, true) => (0x10, 0x207),
            (2, false) => (0x10, 0x208),
            _ => return,
        };
        let mut state = self.buttons.get();
        let Some((prev, next)) = state.set_overlay(flag, down) else {
            self.buttons.set(state);
            return;
        };
        self.buttons.set(state);
        let at = self.cursor_position();
        for (message, wparam) in [(0x200, prev), (message, next)] {
            self.mouse(message, wparam, at);
        }
    }
    /// Presses or releases a virtual key for the overlay's keys.
    pub fn overlay_key(&self, code: u32, down: bool) {
        if self.paused.get() {
            return;
        }
        let Some((key, scan)) = crate::mobile::overlay_key(code) else {
            return;
        };
        if key == 0x11 {
            self.control.set(down);
        }
        let repeat = down && self.keys.borrow().get(key) & 0x80 != 0;
        let alt = (self.keys.borrow().get(0x12) & 0x80 != 0 || (key == 0x12 && down))
            && self.keys.borrow().get(0x11) & 0x80 == 0
            && !(key == 0x11 && down);
        let (message, wparam, lparam) = input::message(key, scan, down, repeat, alt);
        crate::frontend::update_keys(&self.keys.borrow(), message, wparam, lparam);
        self.push(Event::Input {
            message,
            wparam,
            lparam,
        });
    }
    /// Turns the wheel at the mouse position, for the overlay's wheel keys.
    pub fn wheel(&self, notches: i32) {
        if !self.paused.get() {
            self.gesture(Gesture::Scroll(notches));
        }
    }
    /// Moves the virtual cursor by a delta in canvas pixels (e.g. from a gamepad stick).
    pub fn move_cursor_delta(&self, dx: f32, dy: f32) {
        if self.paused.get() {
            return;
        }
        let canvas = self.canvas.get();
        if canvas.0 == 0 || canvas.1 == 0 {
            return;
        }
        let (x, y) = self.cursor.get();
        let nx = (x + dx).clamp(0.0, canvas.0.saturating_sub(1) as f32);
        let ny = (y + dy).clamp(0.0, canvas.1.saturating_sub(1) as f32);
        self.cursor.set((nx, ny));
        self.gamepad_cursor.set(true);
        self.system_pointer.set(false);
        self.show_cursor();
        self.mouse(0x200, self.buttons.get().held(), self.cursor_position());
    }
    fn release_buttons(&self) {
        for (flag, button) in [(1, 0), (2, 1), (0x10, 2)] {
            if self.buttons.get().overlay() & flag != 0 {
                self.mouse_button_code(button, false);
            }
        }
    }
    fn gesture(&self, gesture: Gesture) {
        let canvas = self.canvas.get();
        let rectangle = self.frame_rectangle();
        match gesture {
            Gesture::Keyboard => return self.notify(ViewEvent::Keyboard),
            Gesture::Haptic => return self.notify(ViewEvent::Haptic),
            Gesture::Radial(input) => return self.notify(ViewEvent::Radial(input)),
            Gesture::Move(dx, dy) if self.mode.get() == TouchMode::Trackpad => {
                let (sx, sy) = crate::mobile::touch::magnification_in(rectangle, canvas);
                let (x, y) = self.cursor.get();
                let limit = |v: f32, size: u32| v.clamp(0.0, size.saturating_sub(1) as f32);
                self.cursor.set((
                    limit(x + dx * TRACKPAD_GAIN / sx.max(f32::EPSILON), canvas.0),
                    limit(y + dy * TRACKPAD_GAIN / sy.max(f32::EPSILON), canvas.1),
                ));
                self.show_cursor();
            }
            Gesture::Point(x, y) => {
                let at = crate::mobile::touch::position_in(rectangle, canvas, x, y);
                self.cursor.set(((at & 0xffff) as f32, (at >> 16) as f32));
            }
            _ => {}
        }
        let prev_held = match gesture {
            Gesture::Press(button) | Gesture::Release(button) => {
                let flag = button.flag();
                let down = matches!(gesture, Gesture::Press(_));
                let mut state = self.buttons.get();
                let changed = state.set_gesture(flag, down);
                self.buttons.set(state);
                let Some((prev, _)) = changed else {
                    return;
                };
                prev
            }
            _ => self.buttons.get().held(),
        };
        let (_, message) = crate::mobile::mouse(gesture, self.cursor_position(), prev_held);
        if let Some((message, wparam, lparam)) = message {
            self.mouse(message, wparam, lparam);
        }
    }
    /// Mouse `message` at canvas point `lparam`, or on the guest window
    /// layer shown there.
    fn mouse(&self, message: u32, wparam: u32, lparam: u32) {
        let (x, y) = ((lparam & 0xffff) as f32, (lparam >> 16) as f32);
        let (x, y) =
            crate::mobile::touch::client_point_in(self.frame_rectangle(), self.canvas.get(), x, y);
        let event = Event::mouse(
            &mut self.pointer.borrow_mut(),
            message,
            wparam,
            (f64::from(x), f64::from(y)),
            lparam,
        );
        self.push(event);
    }
    /// The mouse position as a packed client lParam.
    fn cursor_position(&self) -> u32 {
        let (x, y) = self.cursor.get();
        (x as u32 & 0xffff) | (y as u32) << 16
    }
    /// Shows the trackpad, gamepad or pen cursor at the mouse position, or hides it.
    fn show_cursor(&self) {
        let pen = self.pen_cursor.get();
        let style = pen.unwrap_or(CursorStyle::Arrow);
        let point = (pen.is_some()
            || (!self.system_pointer.get()
                && (self.mode.get() == TouchMode::Trackpad || self.gamepad_cursor.get())))
        .then(|| {
            let (x, y) = self.cursor.get();
            crate::mobile::touch::client_point_in(self.frame_rectangle(), self.canvas.get(), x, y)
        });
        #[cfg(target_os = "ios")]
        if let Some(host) = self.host.borrow().as_ref() {
            host.set_cursor(point, style);
        }
        #[cfg(target_os = "android")]
        self.notify(ViewEvent::Cursor(point, style));
    }
    /// Offers a physical key; true when the game took it. `repeat` says the
    /// system repeats a key already down, and `claimed` that the overlay
    /// takes new presses ([`HeldKeys`]).
    pub fn key(&self, key_code: i32, mut down: bool, repeat: bool, claimed: bool) -> bool {
        if self.paused.get() {
            return false;
        }
        let Some((key, scan)) = input::key(key_code) else {
            return false;
        };
        let owner = self
            .physical_keys
            .borrow_mut()
            .event(key_code, down, repeat, claimed);
        let KeyOwner::Game { repeat } = owner else {
            return false;
        };
        if key == 0x11 {
            // The key takes over from the overlay's lock.
            if down && self.ctrl_lock.borrow_mut().clear() {
                self.notify(ViewEvent::CtrlUnlocked);
            }
            if self.toggle_control.get() {
                if !down || repeat {
                    return true;
                }
                down = !self.control.get();
            }
            self.control.set(down);
        }
        self.keys.borrow().set(key, down);
        let alt =
            self.keys.borrow().get(0x12) & 0x80 != 0 && self.keys.borrow().get(0x11) & 0x80 == 0;
        let (message, wparam, lparam) = input::message(key, scan, down, repeat, alt);
        self.push(Event::Input {
            message,
            wparam,
            lparam,
        });
        true
    }
    pub(crate) fn bind_keys(&self, keys: Arc<adv_sync::input::KeyState>) {
        *self.keys.borrow_mut() = keys;
    }
    #[cfg(target_os = "android")]
    pub(crate) fn bind(&self, keys: Arc<adv_sync::input::KeyState>, sink: SurfaceSink) {
        self.bind_keys(keys);
        *self.surface_sink.borrow_mut() = Some(sink);
    }
    #[cfg(target_os = "android")]
    pub(crate) fn unbind(&self) {
        self.surface_sink.borrow_mut().take();
    }
    pub(crate) fn hub(&self) -> &Self {
        self
    }
    fn signal_wake(&self) {
        if let Some(wake) = self.wake.borrow().as_ref() {
            wake.signal();
        }
    }
    pub(crate) fn push(&self, event: Event) {
        if self.events.borrow().len() == 4096 {
            *self.error.borrow_mut() = Some("mobile input queue capacity exceeded".into());
        } else {
            self.events.borrow_mut().push(event);
        }
        self.signal_wake();
    }
    pub(crate) fn activate(&self, active: bool) {
        self.active.set(active);
        if !active {
            self.push(Event::FocusLost);
        }
        self.push(Event::Input {
            message: 0x1c,
            wparam: u32::from(active),
            lparam: 0,
        });
    }
    pub(crate) fn pause(&self, paused: bool) {
        self.paused.set(paused);
        let cancelled = self.gestures.borrow_mut().set_mode(self.mode.get());
        for gesture in cancelled {
            if let Gesture::Radial(input) = gesture {
                self.notify(ViewEvent::Radial(input));
            }
        }
        for output in self.pen.borrow_mut().reset() {
            match output {
                PenOutput::Unprepare => self.notify(ViewEvent::Radial(RadialInput::Unprepare)),
                PenOutput::CloseRadial => self.notify(ViewEvent::Radial(RadialInput::Cancel)),
                _ => {}
            }
        }
        if self.pen_cursor.take().is_some() {
            self.show_cursor();
        }
        self.palms.borrow_mut().clear();
        *self.mouse.borrow_mut() = Mouse::default();
        self.buttons.set(ButtonState::default());
        self.events.borrow_mut().retain(|event| {
            !matches!(
                event,
                Event::Input { .. }
                    | Event::WindowInput { .. }
                    | Event::Menu(_)
                    | Event::Dialog(_)
                    | Event::Text(..)
            )
        });
        self.clear_control_latch();
        self.push(Event::FocusLost);
        self.push(Event::Paused(paused));
    }
    pub(crate) fn request_close(&self) {
        self.push(Event::Close);
    }
    pub(crate) fn force_close(&self) {
        self.push(Event::ForceClose);
    }
    pub(crate) fn clear_control_latch(&self) {
        if self.ctrl_lock.borrow_mut().clear() {
            self.notify(ViewEvent::CtrlUnlocked);
        }
        self.control.set(false);
        self.physical_keys.borrow_mut().clear();
        self.keys.borrow().release_all();
    }
    pub(crate) fn fast_forward_toggle(&self) -> bool {
        self.toggle_control.get()
    }
    pub(crate) fn set_fast_forward_toggle(&self, toggle: bool) {
        if self.toggle_control.replace(toggle) != toggle {
            self.clear_control_latch();
            self.push(Event::FocusLost);
        }
    }

    pub(crate) fn create_display(
        &self,
        software: bool,
        wake: adv_sync::WakeEvent,
        cache_dir: Option<std::path::PathBuf>,
    ) -> Result<(crate::display::Startup, crate::display::Ui), String> {
        #[cfg(target_os = "android")]
        {
            let window = self.window.get().ok_or("the Android view has no surface")?;
            let view_size = self.client.get();
            let pipeline_cache_dir = cache_dir.clone();
            crate::display::open_with(software, cache_dir, |device, queue| {
                let caps = crate::display::platform_caps(Some(&device));
                let compositor = match unsafe {
                    adv_display::compositor::android::SurfaceCompositor::new(window, caps)
                } {
                    Ok(compositor) => compositor,
                    Err(e) => return Ok(Err(format!("SurfaceControl: {e:?}"))),
                };
                crate::display::channel_with_cache(
                    device,
                    queue,
                    Box::new(compositor),
                    view_size,
                    wake.clone(),
                    pipeline_cache_dir.as_deref(),
                )
                .map(Ok)
            })
        }
        #[cfg(target_os = "ios")]
        {
            let pipeline_cache_dir = cache_dir.clone();
            let (device, queue) = crate::display::open(software, cache_dir)?;
            let host = self.host.borrow();
            let host = host.as_ref().ok_or("the iOS view is gone")?;
            crate::display::apple_channel(
                device,
                queue,
                host.display_layer(),
                host.contentScaleFactor(),
                self.client.get(),
                wake,
                pipeline_cache_dir.as_deref(),
            )
        }
    }
    /// View pixels per point: what native windows are drawn at.
    #[cfg(target_os = "ios")]
    pub(crate) fn native_scale(&self) -> f64 {
        self.host.borrow().as_ref().unwrap().contentScaleFactor()
    }
    /// View pixels per density-independent pixel: what native windows are
    /// drawn at.
    #[cfg(target_os = "android")]
    pub(crate) fn native_scale(&self) -> f64 {
        self.screen
            .borrow()
            .as_ref()
            .map_or(1., |(_, scale)| *scale)
    }
    pub(crate) fn native_client_size(&self) -> Result<(u32, u32), String> {
        Ok(if self.has_surface() && self.active.get() {
            self.client.get()
        } else {
            (0, 0)
        })
    }
    pub(crate) fn native_canvas(&self, canvas: (u32, u32)) -> Result<bool, String> {
        let changed = canvas.0 != 0 && canvas.1 != 0 && self.canvas.replace(canvas) != canvas;
        if changed {
            let (x, y) = self.cursor.get();
            let limit = |v: f32, size: u32| v.min(size.saturating_sub(1) as f32);
            self.cursor.set((limit(x, canvas.0), limit(y, canvas.1)));
            self.show_cursor();
            #[cfg(target_os = "android")]
            self.report_layout();
        }
        Ok(changed)
    }
    pub(crate) fn presentation(
        &self,
        menu: &adv_runtime::MenuBar,
        dialogs: &adv_runtime::DialogSet,
    ) -> Result<(), String> {
        // A dialog can come before the first frame (a startup prompt), so
        // the overlay hears about it whether or not the game has drawn.
        if *self.dialogs.borrow() != *dialogs {
            *self.dialogs.borrow_mut() = dialogs.clone();
            self.notify(ViewEvent::Dialogs(dialogs.clone()));
        }
        if *self.menu.borrow() != *menu {
            *self.menu.borrow_mut() = menu.clone();
            self.notify(ViewEvent::Menu(menu.clone()));
        }
        self.error.borrow_mut().take().map_or(Ok(()), Err)
    }
    pub(crate) fn take_events(&self) -> Vec<Event> {
        self.poll_gestures();
        self.events.borrow_mut().drain(..).collect()
    }
    pub(crate) fn watch(&self, wake: WakeEvent) {
        *self.wake.borrow_mut() = Some(wake);
    }
    pub(crate) fn hide(&self) {
        self.pause(true);
    }
    /// A mobile view cannot be minimized; the next touch restores the guest.
    pub(crate) fn minimize(&self) {}
    pub(crate) fn open_link(&self, url: String) {
        self.notify(ViewEvent::OpenLink(url));
    }
    pub(crate) fn set_video_cursor_regions(&self, _: Arc<[adv_runtime::VideoCursorRegion]>) {}
    pub(crate) fn frame_presented(&self) {
        self.frame_clock.set(true);
    }
}
impl GameView {
    #[cfg(target_os = "android")]
    fn has_surface(&self) -> bool {
        self.window.get().is_some()
    }
    /// The layer persists; a view outside any window has nothing to show.
    #[cfg(target_os = "ios")]
    fn has_surface(&self) -> bool {
        self.host
            .borrow()
            .as_ref()
            .is_some_and(|host| host.window().is_some())
    }
    /// Whether the iOS display link is permitted to run (visible, active, unpaused).
    #[cfg(target_os = "ios")]
    pub(crate) fn frame_clock_allowed(&self) -> bool {
        self.has_surface() && self.active.get() && !self.paused.get()
    }
}
#[cfg(target_os = "android")]
impl Drop for GameView {
    fn drop(&mut self) {
        if let Some(window) = self.window.take() {
            unsafe {
                ndk_sys::ANativeWindow_release(window.as_ptr());
            }
        }
    }
}
