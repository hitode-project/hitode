//! Native game input and Metal presentation surface.
use super::*;
use objc2_app_kit::NSView;

use objc2_quartz_core::{CADisplayLink, CAFrameRateRange, CALayer};
use std::time::Duration;

pub struct Input {
    hub: Rc<Hub>,

    width: u32,
    height: u32,
    cursor_visible: bool,
    cursor_hidden: bool,
    regions: Arc<[adv_runtime::VideoCursorRegion]>,
    wheel: f64,
    modifiers: usize,
    toggle_control: bool,
    control_latched: bool,
    synth_cursor: Option<(f64, f64)>,
    synth_buttons: u32,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Input>]
    pub struct GameView;
    unsafe impl NSObjectProtocol for GameView {}
    impl GameView {
        #[unsafe(method(viewDidMoveToWindow))]
        fn moved_to_window(&self) {
            let hub = self.hub();
            hub.main.set(self.window().map_or(0, |window| Retained::as_ptr(&window) as usize));
            hub.push(Event::Repaint);
        }
        #[unsafe(method(setFrameSize:))]
        fn resize(&self, size: NSSize) {
            let changed = NSView::frame(self).size != size;
            unsafe { let _: () = msg_send![super(self), setFrameSize: size]; }
            self.hub().push(Event::Repaint);
            if changed && self.inLiveResize() {
                self.request_frame();
            }
        }
        #[unsafe(method(viewDidChangeBackingProperties))]
        fn backing_changed(&self) { self.hub().push(Event::Repaint); }
        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            let mut input = self.ivars().borrow_mut();
            input.control_latched = false;
            input.synth_buttons = 0;
            input.modifiers &= !TRACKED_MODIFIERS;
            input.hub.push(Event::FocusLost);
            if input.cursor_hidden { NSCursor::unhide(); input.cursor_hidden = false; }
            true
        }
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool { true }
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.ensure_first_responder();
            self.ivars().borrow_mut().handle(self, event);
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.ensure_first_responder();
            self.ivars().borrow_mut().handle(self, event);
        }
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.ensure_first_responder();
            self.ivars().borrow_mut().handle(self, event);
        }
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) { self.ivars().borrow_mut().handle(self, event); }
        #[unsafe(method(frameClockFired:))]
        fn frame_clock_fired(&self, link: &CADisplayLink) { self.frame(link); }
    }
);

impl GameView {
    pub(super) fn viewport(&self, canvas: (u32, u32), hub: &Hub) -> Viewport {
        let scale = self
            .window()
            .map_or(1.0, |window| window.backingScaleFactor());

        if let Some(p) = hub.placement.get() {
            let [x, y, width, height] = p.rectangle.map(|v| f64::from(v) / scale);
            return Viewport {
                x,
                y,
                width,
                height,
            };
        }
        Viewport::scaled(self.client(), canvas, hub.scaling.get(), scale)
    }
    fn ensure_first_responder(&self) {
        if !self.hub().main_enabled.get() {
            return;
        }
        let Some(window) = self.window() else {
            return;
        };
        if !window.isKeyWindow() {
            return;
        }
        let already = window.firstResponder().is_some_and(|responder| {
            std::ptr::eq(
                Retained::as_ptr(&responder).cast::<()>(),
                std::ptr::from_ref(self).cast::<()>(),
            )
        });
        if !already {
            window.makeFirstResponder(Some(self));
        }
    }
    pub(crate) fn clear_control_latch(&self) {
        let mut input = self.ivars().borrow_mut();
        input.release_modifiers();
        if input.control_latched {
            input.control_latched = false;
            let (message, wparam, lparam) =
                keys::message(keys::key(0x3b).unwrap(), false, false, false);
            input.hub.push(Event::Input {
                message,
                wparam,
                lparam,
            });
        }
    }
    pub(crate) fn clear_modifiers(&self) {
        let mut input = self.ivars().borrow_mut();
        input.modifiers &= !TRACKED_MODIFIERS;
        input.control_latched = false;
    }
    pub(crate) fn fast_forward_toggle(&self) -> bool {
        self.ivars().borrow().toggle_control
    }
    pub(super) fn pressed_mouse_buttons(&self) -> u32 {
        let synthetic = self.ivars().borrow().synth_buttons;
        (NSEvent::pressedMouseButtons() as u32 & 7) | (synthetic & 3) | ((synthetic & 0x10) >> 2)
    }
    pub(crate) fn set_fast_forward_toggle(&self, toggle: bool) {
        let mut input = self.ivars().borrow_mut();
        if input.toggle_control != toggle {
            input.toggle_control = toggle;
            input.control_latched = false;
            input.hub.push(Event::FocusLost);
        }
    }

    /// Mouse lParams are client points, mapped like physical input.
    pub(crate) fn post_input(&self, message: u32, wparam: u32, lparam: u32) -> Result<(), String> {
        let lparam = if (0x200..=0x20a).contains(&message) {
            let (x, y) = (
                f64::from(lparam as u16 as i16),
                f64::from((lparam >> 16) as u16 as i16),
            );
            let viewport = self.viewport(self.hub().canvas.get(), &self.hub());
            let (x, y) =
                viewport.position(x, y, self.hub().canvas.get().0, self.hub().canvas.get().1);
            u32::from(x as u16) | (u32::from(y as u16) << 16)
        } else {
            lparam
        };
        self.hub().push(Event::Input {
            message,
            wparam,
            lparam,
        });
        Ok(())
    }

    pub(crate) fn create_display(
        &self,
        software: bool,
        wake: adv_sync::WakeEvent,
        cache_dir: Option<std::path::PathBuf>,
    ) -> Result<(crate::display::Startup, crate::display::Ui), String> {
        let layer = self.layer().unwrap();
        let scale = self.native_scale();
        let size = self.native_client_size()?;
        let pipeline_cache_dir = cache_dir.clone();
        crate::display::open_with(software, cache_dir, |device, queue| {
            Ok(crate::display::apple_channel(
                device,
                queue,
                layer.clone(),
                scale,
                size,
                wake.clone(),
                pipeline_cache_dir.as_deref(),
            ))
        })
    }

    pub(crate) fn native_scale(&self) -> f64 {
        self.window().map_or(1., |w| w.backingScaleFactor())
    }
    pub(crate) fn native_client_size(&self) -> Result<(u32, u32), String> {
        if self.hub().occluded.get() || self.hub().sleeping.get() {
            return Ok((0, 0));
        }
        let (width, height) = self.client();
        let scale = self
            .window()
            .map_or(1.0, |window| window.backingScaleFactor());
        Ok((
            (width * scale).round() as u32,
            (height * scale).round() as u32,
        ))
    }

    pub(crate) fn native_canvas(&self, canvas: (u32, u32)) -> Result<bool, String> {
        if canvas.0 == 0 || canvas.1 == 0 {
            return Ok(false);
        }
        let changed = self.hub().canvas.get() != canvas;
        self.canvas(canvas.0, canvas.1);
        Ok(changed)
    }

    pub(crate) fn presentation(
        &self,
        menu: &adv_runtime::MenuBar,
        dialogs: &adv_runtime::DialogSet,
    ) -> Result<(), String> {
        let hub = self.hub();
        let enabled = dialogs
            .dialogs
            .iter()
            .filter(|dialog| {
                dialog.owner != 0
                    && !dialogs
                        .dialogs
                        .iter()
                        .any(|owner| owner.target.hwnd == dialog.owner)
            })
            .map(|dialog| dialog.owner_enabled)
            .reduce(|left, right| left && right);
        hub.main_enabled
            .set(enabled.unwrap_or(menu.key.window == 0 || menu.key.enabled));
        if let Some(error) = hub.dialogs.take_error() {
            return Err(error);
        }
        Ok(())
    }
    pub(crate) fn canvas_size(&self) -> (u32, u32) {
        self.hub().canvas.get()
    }
    pub(crate) fn watch(&self, wake: WakeEvent) {
        *self.hub().wake.borrow_mut() = Some(wake);
    }
    pub(crate) fn take_events(&self) -> Vec<Event> {
        self.hub().events.borrow_mut().drain(..).collect()
    }
    pub(crate) fn hide(&self) {
        self.setHidden(true);
        let hub = self.hub();
        hub.occluded.set(true);
        hub.pause_frame_clock();
    }
    /// The window goes to the Dock; deminiaturizing it restores the guest.
    pub(crate) fn minimize(&self) {
        if let Some(window) = self.window() {
            window.miniaturize(None);
        }
    }

    /// Opens a web or mail address in the user's default application.
    pub(crate) fn open_link(&self, url: String) {
        use objc2_foundation::{NSString, NSURL};
        if let Some(url) = NSURL::URLWithString(&NSString::from_str(&url)) {
            objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }

    pub(crate) fn frame_presented(&self) {
        self.request_frame();
    }

    /// Starts the display-link frame clock where AppKit provides one (macOS
    /// 14). It stays paused until `request_frame`, stays active across bursts
    /// via idle hysteresis, and pauses cleanly after quiet callbacks or hide.
    pub(crate) fn start_frame_clock(&self, on_frame: Rc<dyn Fn()>) {
        let hub = self.hub();
        let available: bool =
            unsafe { msg_send![self, respondsToSelector: sel!(displayLinkWithTarget:selector:)] };
        if hub.link.borrow().is_some() || !available {
            return;
        }
        let link = unsafe { self.displayLinkWithTarget_selector(self, sel!(frameClockFired:)) };
        link.setPaused(true);
        // The guest is told the display runs at 60 Hz.
        link.setPreferredFrameRateRange(CAFrameRateRange {
            minimum: 30.0,
            maximum: 60.0,
            preferred: 60.0,
        });
        unsafe {
            link.addToRunLoop_forMode(
                &objc2_foundation::NSRunLoop::mainRunLoop(),
                objc2_foundation::NSRunLoopCommonModes,
            );
        }
        hub.frame_clock.set(Default::default());
        *hub.on_frame.borrow_mut() = Some(on_frame);
        *hub.link.borrow_mut() = Some(link);
    }
    /// Invalidating the link releases its strong reference to this view.
    pub(crate) fn stop_frame_clock(&self) {
        let hub = self.hub();
        hub.pause_frame_clock();
        if let Some(link) = hub.link.borrow_mut().take() {
            link.invalidate();
        }
        hub.on_frame.borrow_mut().take();
        hub.vsync.clear();
    }
    /// Keeps the display link active for this frame and its burst tail; false
    /// when the timer fallback is in use.
    pub(crate) fn request_frame(&self) -> bool {
        self.hub().request_frame()
    }
    fn frame(&self, link: &CADisplayLink) {
        let hub = self.hub();
        if hub.occluded.get() || hub.sleeping.get() {
            hub.pause_frame_clock();
            return;
        }
        let mut clock = hub.frame_clock.get();
        let pause = clock.on_callback();
        hub.frame_clock.set(clock);
        if pause {
            link.setPaused(true);
        }

        let period = link.duration();
        if period > 0.0 {
            let now = std::time::Instant::now();
            let ago = (objc2_quartz_core::CACurrentMediaTime() - link.timestamp()).max(0.0);
            let at = now.checked_sub(Duration::from_secs_f64(ago)).unwrap_or(now);
            hub.vsync.publish(at, Duration::from_secs_f64(period));
        }
        let on_frame = hub.on_frame.borrow().clone();
        if let Some(on_frame) = on_frame {
            on_frame();
        }
    }
    pub(crate) fn vsync(&self) -> Arc<adv_sync::vsync::Vsync> {
        self.hub().vsync.clone()
    }
    pub fn new(width: u32, height: u32) -> Result<Retained<Self>, String> {
        let mtm = MainThreadMarker::new().ok_or("the game view must run on the main thread")?;
        let hub = Rc::new(Hub::default());
        hub.canvas.set((width, height));
        hub.main_enabled.set(true);

        let this = Self::alloc(mtm).set_ivars(RefCell::new(Input {
            hub,

            width,
            height,
            cursor_visible: true,
            cursor_hidden: false,
            regions: Arc::from([]),
            wheel: 0.0,
            modifiers: 0,
            toggle_control: false,
            control_latched: false,
            synth_cursor: None,
            synth_buttons: 0,
        }));
        let view: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(f64::from(width.max(1)), f64::from(height.max(1))))]
        };
        view.setWantsLayer(true);
        // The base layer is the letterbox; `place` positions the frame's layer
        // over it, and Core Animation scales the drawable into that rectangle.
        let base = CALayer::new();
        let black = objc2_core_graphics::CGColor::new_generic_gray(0.0, 1.0);
        base.setBackgroundColor(Some(&black));
        base.setOpaque(true);

        view.setLayer(Some(&base));
        view.place(None);
        Ok(view)
    }
    /// Show the frame at `placement.rectangle` (client pixels), or across the
    /// client without one. Implicit animations would blend old and new frames.
    pub(crate) fn place(&self, placement: Option<crate::display::Placement>) {
        {
            self.hub().placement.set(placement);
        }
    }
    /// The guest window layers presented over the frame.
    pub(crate) fn place_windows(&self, layers: Arc<[crate::display::WindowLayer]>) {
        self.hub().pointer.borrow_mut().set_layers(layers);
    }

    pub(crate) fn hub(&self) -> Rc<Hub> {
        self.ivars().borrow().hub.clone()
    }
    pub(super) fn client(&self) -> (f64, f64) {
        let size = self.bounds().size;
        (size.width, size.height)
    }
    pub(super) fn canvas(&self, width: u32, height: u32) {
        let mut input = self.ivars().borrow_mut();
        input.width = width;
        input.height = height;
        input.hub.canvas.set((width, height));
        drop(input);
        if let Some(parent) = unsafe { self.superview() }
            && let Some(container) = parent.downcast_ref::<GameContainer>()
        {
            container.fit_canvas((width, height));
        }
    }
    pub(super) fn set_cursor_visible(&self, visible: bool) {
        let mut input = self.ivars().borrow_mut();
        if input.cursor_visible != visible {
            input.cursor_visible = visible;
            input.update_cursor(self, None);
        }
    }
    pub(crate) fn set_video_cursor_regions(&self, regions: Arc<[adv_runtime::VideoCursorRegion]>) {
        let mut input = self.ivars().borrow_mut();
        input.regions = regions;
        input.update_cursor(self, None);
    }

    fn resolve_synth_cursor(&self, input: &mut Input) -> (f64, f64) {
        if let Some(pos) = input.synth_cursor {
            return pos;
        }
        let w = f64::from(input.width.max(1));
        let h = f64::from(input.height.max(1));
        if let Some(window) = self.window() {
            let loc = self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
            let (cw, ch) = self.client();
            let (x, y) = (loc.x, ch - loc.y);
            if x >= 0.0 && y >= 0.0 && x < cw && y < ch {
                let viewport = self.viewport((input.width, input.height), &input.hub);
                let (gx, gy) = viewport.position(x, y, input.width, input.height);
                if gx >= 0 && gy >= 0 && gx < input.width as i32 && gy < input.height as i32 {
                    let pos = (f64::from(gx), f64::from(gy));
                    input.synth_cursor = Some(pos);
                    return pos;
                }
            }
        }
        let center = (w / 2.0, h / 2.0);
        input.synth_cursor = Some(center);
        center
    }

    fn canvas_to_client(&self, input: &Input, gx: f64, gy: f64) -> ((f64, f64), (f64, f64)) {
        let viewport = self.viewport((input.width, input.height), &input.hub);
        let w = f64::from(input.width.max(1));
        let h = f64::from(input.height.max(1));
        let cx = viewport.x + (gx / w) * viewport.width;
        let cy = viewport.y + (gy / h) * viewport.height;
        let backing = self.window().map_or(1.0, |win| win.backingScaleFactor());
        ((cx, cy), (cx * backing, cy * backing))
    }

    /// Presses or releases a Win32 virtual key from a synthetic source (e.g. gamepad).
    pub fn overlay_key(&self, code: u32, down: bool) {
        let hub = self.hub();
        if !hub.main_enabled.get() {
            return;
        }
        let Some((key, scan)) = crate::mobile::overlay_key(code) else {
            return;
        };
        let (message, wparam, lparam) = crate::mobile::key_message(key, scan, down, false, false);
        hub.push(Event::Input {
            message,
            wparam,
            lparam,
        });
    }

    /// Presses or releases left (`0`), right (`1`), or middle (`2`) mouse button synthetically.
    pub fn mouse_button_code(&self, button: u8, down: bool) {
        let (flag, message) = match (button, down) {
            (0, true) => (1u32, 0x201u32),
            (0, false) => (1, 0x202),
            (1, true) => (2, 0x204),
            (1, false) => (2, 0x205),
            (2, true) => (0x10, 0x207),
            (2, false) => (0x10, 0x208),
            _ => return,
        };
        let mut input = self.ivars().borrow_mut();
        let held = input.synth_buttons;
        if down == (held & flag != 0) {
            return;
        }
        let buttons = if down { held | flag } else { held & !flag };
        input.synth_buttons = buttons;
        let (gx, gy) = self.resolve_synth_cursor(&mut input);
        let (_, at) = self.canvas_to_client(&input, gx, gy);
        let position = u32::from(gx as u16) | (u32::from(gy as u16) << 16);
        input.hub.mouse(0x200, held, at, position);
        input.hub.mouse(message, buttons, at, position);
    }

    /// Sends a synthetic scroll wheel event at the current cursor position.
    pub fn wheel(&self, notches: i32) {
        if notches == 0 {
            return;
        }
        let mut input = self.ivars().borrow_mut();
        let (gx, gy) = self.resolve_synth_cursor(&mut input);
        let (_, at) = self.canvas_to_client(&input, gx, gy);
        let delta = (notches * 120).clamp(-32768, 32767) as i16;
        let wparam = (u32::from(delta as u16) << 16) | (input.synth_buttons & 0x1f);
        let position = u32::from(gx as u16) | (u32::from(gy as u16) << 16);
        input.hub.mouse(0x20a, wparam, at, position);
    }

    /// Moves the cursor by a delta in canvas pixels and warps the macOS pointer when focused.
    pub fn move_cursor_delta(&self, dx: f32, dy: f32) {
        let mut input = self.ivars().borrow_mut();
        if input.width == 0 || input.height == 0 {
            return;
        }
        let (gx, gy) = self.resolve_synth_cursor(&mut input);
        let nx = (gx + f64::from(dx)).clamp(0.0, f64::from(input.width.saturating_sub(1)));
        let ny = (gy + f64::from(dy)).clamp(0.0, f64::from(input.height.saturating_sub(1)));
        input.synth_cursor = Some((nx, ny));
        let ((cx, cy), at) = self.canvas_to_client(&input, nx, ny);
        let position = u32::from(nx as u16) | (u32::from(ny as u16) << 16);
        let buttons = input.synth_buttons;
        input.hub.mouse(0x200, buttons, at, position);
        if let Some(window) = self.window()
            && window.isKeyWindow()
        {
            let (_, ch) = self.client();
            let view_pt = NSPoint::new(cx, ch - cy);
            let win_pt = self.convertPoint_toView(view_pt, None);
            let screen_rect =
                window.convertRectToScreen(NSRect::new(win_pt, NSSize::new(0.0, 0.0)));
            let mtm = self.mtm();
            if let Some(primary) = objc2_app_kit::NSScreen::screens(mtm).firstObject() {
                let primary_h = primary.frame().size.height;
                let cg_pt = objc2_core_foundation::CGPoint::new(
                    screen_rect.origin.x,
                    primary_h - screen_rect.origin.y,
                );
                unsafe extern "C" {
                    fn CGWarpMouseCursorPosition(point: objc2_core_foundation::CGPoint) -> i32;
                }
                unsafe {
                    let _ = CGWarpMouseCursorPosition(cg_pt);
                }
            }
        }
    }
}
impl Drop for Input {
    fn drop(&mut self) {
        if self.cursor_hidden {
            NSCursor::unhide();
        }
    }
}

impl Hub {
    fn mouse(&self, message: u32, wparam: u32, at: (f64, f64), canvas: u32) {
        let event = Event::mouse(&mut self.pointer.borrow_mut(), message, wparam, at, canvas);
        if self.main_enabled.get() || matches!(event, Event::WindowInput { .. }) {
            self.push(event);
        }
    }
}

const MODIFIER_KEYS: [(u16, usize, NSEventModifierFlags); 6] = [
    (0x38, LEFT_SHIFT, NSEventModifierFlags::Shift),
    (0x3c, RIGHT_SHIFT, NSEventModifierFlags::Shift),
    (0x3b, LEFT_CONTROL, NSEventModifierFlags::Control),
    (0x3e, RIGHT_CONTROL, NSEventModifierFlags::Control),
    (0x3a, LEFT_ALT, NSEventModifierFlags::Option),
    (0x3d, RIGHT_ALT, NSEventModifierFlags::Option),
];
const TRACKED_MODIFIERS: usize =
    LEFT_SHIFT | RIGHT_SHIFT | LEFT_CONTROL | RIGHT_CONTROL | LEFT_ALT | RIGHT_ALT;

fn modifier_bit(code: u16) -> Option<usize> {
    match code {
        0x38 => Some(LEFT_SHIFT),
        0x3c => Some(RIGHT_SHIFT),
        0x3b => Some(LEFT_CONTROL),
        0x3e => Some(RIGHT_CONTROL),
        0x3a => Some(LEFT_ALT),
        0x3d => Some(RIGHT_ALT),
        0x39 => Some(CAPS_LOCK),
        _ => None,
    }
}

impl Input {
    fn release_modifier_bit(&mut self, code: u16, bit: usize) {
        if self.modifiers & bit == 0 {
            return;
        }
        self.modifiers &= !bit;
        if self.toggle_control && matches!(bit, LEFT_CONTROL | RIGHT_CONTROL) {
            return;
        }
        if let Some(key) = keys::key(code) {
            let alt = self.modifiers & (LEFT_ALT | RIGHT_ALT) != 0
                && self.modifiers & (LEFT_CONTROL | RIGHT_CONTROL) == 0;
            let (message, wparam, lparam) = keys::message(key, false, false, alt);
            self.hub.push(Event::Input {
                message,
                wparam,
                lparam,
            });
        }
    }

    /// Releases every modifier currently believed held by the guest (e.g. when a
    /// host `Command` shortcut or focus loss interrupts modifier key-up).
    fn release_modifiers(&mut self) {
        for &(code, bit, _) in &MODIFIER_KEYS {
            self.release_modifier_bit(code, bit);
        }
    }

    /// Reconciles tracked modifiers against the live AppKit flags on an incoming
    /// event so a key-up eaten by a global grab (such as a screenshot overlay)
    /// never leaves Shift/Ctrl/Alt stuck down in the guest.
    fn reconcile_modifiers(&mut self, flags: NSEventModifierFlags, skip_code: Option<u16>) {
        for &(code, bit, mask) in &MODIFIER_KEYS {
            if skip_code == Some(code) {
                continue;
            }
            if self.modifiers & bit != 0 && !flags.contains(mask) {
                self.release_modifier_bit(code, bit);
            }
        }
    }

    /// Translates input for the canvas; returns whether AppKit still gets it.
    fn handle(&mut self, view: &GameView, event: &NSEvent) -> bool {
        let main = self.hub.main.get();
        let in_main = event
            .window(view.mtm())
            .is_some_and(|window| Retained::as_ptr(&window) as usize == main);
        let kind = event.r#type();
        match kind {
            NSEventType::KeyDown | NSEventType::KeyUp => {
                let flags = event.modifierFlags();
                if !in_main || flags.contains(NSEventModifierFlags::Command) {
                    if in_main
                        && self.hub.main_enabled.get()
                        && flags.contains(NSEventModifierFlags::Command)
                    {
                        self.release_modifiers();
                    }
                    return true;
                }
                if self.hub.main_enabled.get() {
                    self.reconcile_modifiers(flags, None);
                    if let Some(key) = keys::key(event.keyCode()) {
                        let alt = flags.contains(NSEventModifierFlags::Option)
                            && !flags.contains(NSEventModifierFlags::Control);
                        let down = kind == NSEventType::KeyDown;
                        let (message, wparam, lparam) =
                            keys::message(key, down, down && event.isARepeat(), alt);
                        self.hub.push(Event::Input {
                            message,
                            wparam,
                            lparam,
                        });
                    }
                }
                // Unhandled keys would only beep.
                false
            }
            NSEventType::FlagsChanged => {
                let flags = event.modifierFlags();
                let raw = flags.0;
                if flags.contains(NSEventModifierFlags::Command) {
                    if in_main && self.hub.main_enabled.get() {
                        self.release_modifiers();
                    } else {
                        self.modifiers &= !TRACKED_MODIFIERS;
                    }
                    self.modifiers = (self.modifiers & !CAPS_LOCK) | (raw & CAPS_LOCK);
                    return true;
                }
                if in_main && self.hub.main_enabled.get() {
                    let code = event.keyCode();
                    self.reconcile_modifiers(flags, Some(code));
                    if let Some(bit) = modifier_bit(code) {
                        let changed = (raw ^ self.modifiers) & bit;
                        self.modifiers = (self.modifiers & !bit) | (raw & bit);
                        self.modifier(code, raw, changed);
                    }
                } else {
                    self.modifiers = (self.modifiers & !CAPS_LOCK) | (raw & CAPS_LOCK);
                }
                true
            }
            NSEventType::LeftMouseDown
            | NSEventType::LeftMouseUp
            | NSEventType::LeftMouseDragged
            | NSEventType::RightMouseDown
            | NSEventType::RightMouseUp
            | NSEventType::RightMouseDragged
            | NSEventType::OtherMouseDown
            | NSEventType::OtherMouseUp
            | NSEventType::OtherMouseDragged
            | NSEventType::MouseMoved
            | NSEventType::ScrollWheel => {
                if in_main {
                    if self.hub.main_enabled.get() {
                        self.reconcile_modifiers(event.modifierFlags(), None);
                    }
                    self.mouse(view, event, kind);
                }
                true
            }
            _ => true,
        }
    }

    fn modifier(&mut self, code: u16, flags: usize, changed: usize) {
        let bit = match code {
            0x38 => LEFT_SHIFT,
            0x3c => RIGHT_SHIFT,
            0x3b => LEFT_CONTROL,
            0x3e => RIGHT_CONTROL,
            0x3a => LEFT_ALT,
            0x3d => RIGHT_ALT,
            0x39 => CAPS_LOCK,
            _ => return,
        };
        let Some(key) = keys::key(code) else {
            return;
        };
        if changed & bit == 0 {
            return;
        }
        if self.toggle_control && matches!(bit, LEFT_CONTROL | RIGHT_CONTROL) {
            if flags & bit != 0 {
                self.control_latched = !self.control_latched;
                let (message, wparam, lparam) =
                    keys::message(keys::key(0x3b).unwrap(), self.control_latched, false, false);
                self.hub.push(Event::Input {
                    message,
                    wparam,
                    lparam,
                });
            }
            return;
        }
        let alt = |flags: usize| {
            flags & (LEFT_ALT | RIGHT_ALT) != 0 && flags & (LEFT_CONTROL | RIGHT_CONTROL) == 0
        };
        // Each Caps Lock press toggles the light; it is still one key press.
        let presses: &[bool] = if bit == CAPS_LOCK {
            &[true, false]
        } else if flags & bit != 0 {
            &[true]
        } else {
            &[false]
        };
        for &down in presses {
            let (message, wparam, lparam) = keys::message(key, down, false, alt(flags));
            self.hub.push(Event::Input {
                message,
                wparam,
                lparam,
            });
        }
    }

    /// Top-left client points of an event in the main window.
    fn point(&self, view: &GameView, event: &NSEvent) -> (f64, f64) {
        let location = view.convertPoint_fromView(event.locationInWindow(), None);
        let (_, ch) = view.client();
        (location.x, ch - location.y)
    }

    fn mouse(&mut self, view: &GameView, event: &NSEvent, kind: NSEventType) {
        let (x, y) = self.point(view, event);
        let (cw, ch) = view.client();
        self.update_cursor(view, Some((x, y)));
        let inside = x >= 0.0 && y >= 0.0 && x < cw && y < ch;
        let viewport = view.viewport((self.width, self.height), &self.hub);
        let (gx, gy) = viewport.position(x, y, self.width, self.height);
        let backing = view.window().map_or(1.0, |w| w.backingScaleFactor());
        let at = (x * backing, y * backing);
        let on_canvas = (gx >= 0 && gy >= 0 && gx < self.width as i32 && gy < self.height as i32)
            || self.hub.pointer.borrow().over(at);
        let pressed = NSEvent::pressedMouseButtons();
        let flags = event.modifierFlags();
        let mut buttons = u32::from(pressed & 1 != 0)
            | u32::from(pressed & 2 != 0) << 1
            | u32::from(pressed & 4 != 0) << 4;
        if flags.contains(NSEventModifierFlags::Shift) {
            buttons |= 4;
        }
        if flags.contains(NSEventModifierFlags::Control) {
            buttons |= 8;
        }
        let other = event.buttonNumber() == 2;
        let message = match kind {
            NSEventType::LeftMouseDown => 0x201,
            NSEventType::LeftMouseUp => 0x202,
            NSEventType::RightMouseDown => 0x204,
            NSEventType::RightMouseUp => 0x205,
            NSEventType::OtherMouseDown if other => 0x207,
            NSEventType::OtherMouseUp if other => 0x208,
            NSEventType::ScrollWheel => 0x20a,
            NSEventType::OtherMouseDown | NSEventType::OtherMouseUp => return,
            _ => 0x200,
        };
        // Presses and the wheel need the pointer over the canvas; moves and
        // releases keep going while a drag holds the capture.
        if matches!(message, 0x201 | 0x204 | 0x207 | 0x20a) && !(inside && on_canvas) {
            return;
        }
        if message == 0x200 && !inside && buttons & 0x13 == 0 {
            return;
        }
        let wparam = if message == 0x20a {
            let delta = if event.hasPreciseScrollingDeltas() {
                event.scrollingDeltaY() * 4.0
            } else {
                event.scrollingDeltaY() * 120.0
            };
            self.wheel += delta;
            let notches = (self.wheel / 120.0).trunc();
            if notches == 0.0 {
                return;
            }
            self.wheel -= notches * 120.0;
            let delta = (notches * 120.0).clamp(-32768.0, 32767.0) as i16;
            u32::from(delta as u16) << 16 | (buttons & 0x1f)
        } else {
            buttons
        };
        let position = u32::from(gx as u16) | (u32::from(gy as u16) << 16);
        if inside && on_canvas {
            self.synth_cursor = Some((f64::from(gx), f64::from(gy)));
        }
        self.hub.mouse(message, wparam, at, position);
    }

    fn cursor_visible_at(&self, view: &GameView, point: (f64, f64)) -> bool {
        let viewport = view.viewport((self.width, self.height), &self.hub);
        let (x, y) = viewport.position(point.0, point.1, self.width, self.height);
        self.cursor_visible && !adv_runtime::VideoCursorRegion::hidden_at(&self.regions, x, y)
    }

    /// Hides the cursor only over the client area; AppKit counts hides, so
    /// this keeps exactly one outstanding.
    fn update_cursor(&mut self, view: &GameView, point: Option<(f64, f64)>) {
        let point = point.unwrap_or_else(|| {
            let location = view.window().map_or(NSPoint::new(-1.0, -1.0), |window| {
                view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None)
            });
            (location.x, view.client().1 - location.y)
        });
        let (cw, ch) = view.client();
        let inside = point.0 >= 0.0 && point.1 >= 0.0 && point.0 < cw && point.1 < ch;
        let hide = inside
            && view.window().is_some_and(|window| {
                window.isKeyWindow()
                    && window.firstResponder().is_some_and(|responder| {
                        std::ptr::eq(
                            Retained::as_ptr(&responder).cast::<()>(),
                            std::ptr::from_ref(view).cast::<()>(),
                        )
                    })
            })
            && !self.cursor_visible_at(view, point);
        if hide != self.cursor_hidden {
            self.cursor_hidden = hide;
            if hide {
                NSCursor::hide();
            } else {
                NSCursor::unhide();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-IN-1
    #[test]
    fn a_modal_layer_receives_clicks_while_the_main_window_is_disabled() {
        let hub = Hub::default();
        hub.pointer
            .borrow_mut()
            .set_layers(Arc::from([crate::display::WindowLayer {
                id: 7,
                rectangle: [100., 50., 200., 100.],
                size: (100, 50),
            }]));

        for (at, canvas) in [((80., 40.), 40 << 16 | 80), ((110., 60.), 60 << 16 | 110)] {
            hub.mouse(0x201, 1, at, canvas);
            hub.mouse(0x202, 0, at, canvas);
        }

        let events = hub.events.borrow();
        assert_eq!(events.len(), 2);
        for (event, (expected_message, expected_buttons)) in
            events.iter().zip([(0x201, 1), (0x202, 0)])
        {
            assert!(matches!(
                event,
                Event::WindowInput { window: 7, message, wparam, lparam }
                    if (*message, *wparam, *lparam) == (expected_message, expected_buttons, 5 << 16 | 5)
            ));
        }
    }

    // spec: HOST-RUN-2
    #[test]
    fn toggle_control_ignores_physical_releases_and_uses_one_guest_key() {
        let hub = Rc::new(Hub::default());
        let mut input = Input {
            hub: hub.clone(),

            width: 640,
            height: 480,
            cursor_visible: true,
            cursor_hidden: false,
            regions: Arc::from([]),
            wheel: 0.0,
            modifiers: 0,
            toggle_control: true,
            control_latched: false,
            synth_cursor: None,
            synth_buttons: 0,
        };
        input.modifier(0x3b, LEFT_CONTROL, LEFT_CONTROL);
        input.modifier(0x3b, 0, LEFT_CONTROL);
        assert!(input.control_latched);
        input.modifier(0x3e, RIGHT_CONTROL, RIGHT_CONTROL);
        input.modifier(0x3e, 0, RIGHT_CONTROL);
        assert!(!input.control_latched);
        let events: Vec<_> = hub.events.borrow_mut().drain(..).collect();
        assert_eq!(events.len(), 2);
        for (event, down) in events.into_iter().zip([true, false]) {
            let Event::Input {
                message,
                wparam,
                lparam,
            } = event
            else {
                panic!("expected Ctrl");
            };
            assert_eq!(
                (message, wparam, lparam),
                keys::message(keys::key(0x3b).unwrap(), down, false, false)
            );
        }
    }

    #[test]
    fn reconcile_modifiers_releases_keys_missed_during_global_grab() {
        let hub = Rc::new(Hub::default());
        let mut input = Input {
            hub: hub.clone(),
            width: 640,
            height: 480,
            cursor_visible: true,
            cursor_hidden: false,
            regions: Arc::from([]),
            wheel: 0.0,
            modifiers: LEFT_SHIFT | LEFT_ALT,
            toggle_control: false,
            control_latched: false,
            synth_cursor: None,
            synth_buttons: 0,
        };
        // Next event arrives with no modifiers held (e.g. after screenshot grab).
        input.reconcile_modifiers(NSEventModifierFlags::empty(), None);
        assert_eq!(input.modifiers & TRACKED_MODIFIERS, 0);
        let events: Vec<_> = hub.events.borrow_mut().drain(..).collect();
        assert_eq!(events.len(), 2);
        let expected = [
            keys::message(keys::key(0x38).unwrap(), false, false, true),
            keys::message(keys::key(0x3a).unwrap(), false, false, false),
        ];
        for (event, want) in events.into_iter().zip(expected) {
            let Event::Input {
                message,
                wparam,
                lparam,
            } = event
            else {
                panic!("expected key up");
            };
            assert_eq!((message, wparam, lparam), want);
        }
    }

    #[test]
    fn release_modifiers_clears_state_and_allows_subsequent_press() {
        let hub = Rc::new(Hub::default());
        let mut input = Input {
            hub: hub.clone(),
            width: 640,
            height: 480,
            cursor_visible: true,
            cursor_hidden: false,
            regions: Arc::from([]),
            wheel: 0.0,
            modifiers: LEFT_CONTROL | CAPS_LOCK,
            toggle_control: false,
            control_latched: false,
            synth_cursor: None,
            synth_buttons: 0,
        };
        input.release_modifiers();
        // Caps Lock toggle bit is preserved while held modifier keys are cleared.
        assert_eq!(input.modifiers, CAPS_LOCK);
        let events: Vec<_> = hub.events.borrow_mut().drain(..).collect();
        assert_eq!(events.len(), 1);
        let Event::Input {
            message,
            wparam,
            lparam,
        } = events[0]
        else {
            panic!("expected Ctrl up");
        };
        assert_eq!(
            (message, wparam, lparam),
            keys::message(keys::key(0x3b).unwrap(), false, false, false)
        );
    }
}
