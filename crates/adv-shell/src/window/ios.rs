//! The iOS game view: a black `UIView` whose frame sublayer is the
//! presentation `CAMetalLayer`, forwarding touches, a mouse and hardware keys to the
//! shared mobile input policy. The host inserts it below its transparent
//! webview. As on macOS, frames render at canvas size and Core Animation
//! scales the layer, so no display-resolution pass runs (HOST-VIEW-9).
use super::GameView;
pub use crate::mobile::TouchAction;
pub(crate) use crate::mobile::key_message as message;
use crate::mobile::{Insets, Layout, MouseButtons, Occlusion, Rect, WheelTurn, overlay_key};
use crate::overlay::{Router, Target};
use objc2::Message;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, msg_send, sel};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSObjectProtocol, NSSet, NSString};

use objc2_quartz_core::{CALayer, CATransaction};
use objc2_ui_kit::UIViewAutoresizing;
use objc2_ui_kit::{
    UICanvasFeedbackGenerator, UIColor, UIEvent, UIEventButtonMask, UIGestureRecognizer,
    UIGestureRecognizerDelegate, UIGestureRecognizerState, UIHoverGestureRecognizer,
    UIPanGestureRecognizer, UIPencilInteraction, UIPencilInteractionDelegate,
    UIPencilInteractionPhase, UIPencilInteractionSqueeze, UIPencilInteractionTap,
    UIPencilPreferredAction, UIPress, UIPressesEvent, UIRectEdge, UIResponder,
    UIScreenEdgePanGestureRecognizer, UIScrollTypeMask, UITouch, UITouchPhase, UITouchType, UIView,
};
use std::cell::{Cell, RefCell};
use std::rc::Weak;
use std::sync::{Arc, Mutex};

pub struct Ivars {
    game: Weak<GameView>,
    frame: Retained<CALayer>,
    /// Live touches by object address, with the pointer ids the mobile
    /// policy tracks; UIKit reuses one `UITouch` for a finger's lifetime.
    touches: RefCell<Vec<(usize, i32)>>,
    next_pointer: Cell<i32>,
    /// The trackpad or pen cursor, above the frame.
    cursor: Retained<UIView>,
    cursor_style: Cell<crate::mobile::CursorStyle>,
    /// A mouse or trackpad button is down on the view.
    mouse_down: Cell<bool>,
    /// An Apple Pencil hovers over the view.
    pencil_hover: Cell<bool>,
    /// Where the Pencil was last seen, in points, for its feedback.
    pencil_at: Cell<CGPoint>,
    /// Apple Pencil Pro's haptics (iPadOS 17.5 or later).
    feedback: RefCell<Option<Retained<UICanvasFeedbackGenerator>>>,
    /// The layout last reported to the game's host.
    reported: RefCell<Option<Layout>>,
}

define_class!(
    #[unsafe(super(UIView, UIResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    pub struct HostView;
    unsafe impl NSObjectProtocol for HostView {}
    /// Apple Pencil's double tap and squeeze (AND-APP-14), unless the user
    /// set them to do nothing in Settings.
    unsafe impl UIPencilInteractionDelegate for HostView {
        #[unsafe(method(pencilInteractionDidTap:))]
        fn pencil_interaction_did_tap(&self, _: &UIPencilInteraction) {
            self.pencil_shortcut(false, None);
        }
        #[unsafe(method(pencilInteraction:didReceiveTap:))]
        fn pencil_interaction_did_receive_tap(
            &self,
            _: &UIPencilInteraction,
            tap: &UIPencilInteractionTap,
        ) {
            let at = tap.hoverPose().map(|pose| pose.location());
            self.pencil_shortcut(false, at);
        }
        #[unsafe(method(pencilInteraction:didReceiveSqueeze:))]
        fn pencil_interaction_did_receive_squeeze(
            &self,
            _: &UIPencilInteraction,
            squeeze: &UIPencilInteractionSqueeze,
        ) {
            if squeeze.phase() == UIPencilInteractionPhase::Ended {
                let at = squeeze.hoverPose().map(|pose| pose.location());
                self.pencil_shortcut(true, at);
            }
        }
    }
    impl HostView {
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            unsafe { let _: () = msg_send![super(self), layoutSubviews]; }
            self.layout();
        }
        #[unsafe(method(didMoveToWindow))]
        fn did_move_to_window(&self) {
            self.layout();
        }
        #[unsafe(method(canBecomeFirstResponder))]
        fn can_become_first_responder(&self) -> bool {
            true
        }
        #[unsafe(method(touchesBegan:withEvent:))]
        fn touches_began(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            // A tap on the overlay may have left the focus there.
            self.take_keyboard();
            self.touches(touches, event);
        }
        #[unsafe(method(touchesMoved:withEvent:))]
        fn touches_moved(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            self.touches(touches, event);
        }
        #[unsafe(method(touchesEnded:withEvent:))]
        fn touches_ended(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            self.touches(touches, event);
        }
        #[unsafe(method(touchesCancelled:withEvent:))]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            self.touches(touches, event);
        }
        /// Pencil hover (iPadOS 16.1 or later on an iPad that senses it).
        /// A mouse or trackpad also hovers, always at zero height; it moves
        /// the guest's mouse under the pointer the system draws.
        #[unsafe(method(hover:))]
        fn hover(&self, recognizer: &UIHoverGestureRecognizer) {
            let Some(game) = self.ivars().game.upgrade() else {
                return;
            };
            let state = recognizer.state();
            let ended = matches!(
                state,
                UIGestureRecognizerState::Ended
                    | UIGestureRecognizerState::Cancelled
                    | UIGestureRecognizerState::Failed
            );
            if ended {
                if self.ivars().pencil_hover.replace(false) {
                    game.pen_hover_exit();
                }
                return;
            }
            let scale = self.contentScaleFactor();
            let at = recognizer.locationInView(Some(self));
            if !self.ivars().pencil_hover.get() && recognizer.zOffset() <= 0.0 {
                // While a button is down its touch reports the position.
                if !self.ivars().mouse_down.get() {
                    game.mouse_pointer(
                        (at.x * scale) as f32,
                        (at.y * scale) as f32,
                        MouseButtons::default(),
                    );
                }
                return;
            }
            self.ivars().pencil_hover.set(true);
            self.ivars().pencil_at.set(at);
            game.pen_hover(
                (at.x * scale) as f32,
                (at.y * scale) as f32,
                crate::mobile::PenButtons::default(),
            );
        }
        /// A mouse wheel, whose steps the system scales.
        #[unsafe(method(wheel:))]
        fn wheel(&self, recognizer: &UIPanGestureRecognizer) {
            self.scrolled(recognizer, WheelTurn::Step);
        }
        /// Two fingers on a trackpad.
        #[unsafe(method(scroll:))]
        fn scroll(&self, recognizer: &UIPanGestureRecognizer) {
            self.scrolled(recognizer, WheelTurn::Points);
        }
        #[unsafe(method(pressesBegan:withEvent:))]
        fn presses_began(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.presses(presses, true) {
                unsafe { let _: () = msg_send![super(self), pressesBegan: presses, withEvent: event]; }
            }
        }
        #[unsafe(method(pressesEnded:withEvent:))]
        fn presses_ended(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.presses(presses, false) {
                unsafe { let _: () = msg_send![super(self), pressesEnded: presses, withEvent: event]; }
            }
        }
        #[unsafe(method(pressesCancelled:withEvent:))]
        fn presses_cancelled(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.presses(presses, false) {
                unsafe { let _: () = msg_send![super(self), pressesCancelled: presses, withEvent: event]; }
            }
        }
    }
);

impl HostView {
    pub(crate) fn new(game: Weak<GameView>) -> Result<Retained<Self>, String> {
        let mtm = MainThreadMarker::new().ok_or("the game view must run on the main thread")?;

        let frame = CALayer::new();
        let cursor = cursor_view();
        let this = Self::alloc(mtm).set_ivars(Ivars {
            game,
            frame: frame.clone(),
            touches: RefCell::new(Vec::new()),
            next_pointer: Cell::new(0),
            cursor: cursor.clone(),
            cursor_style: Cell::new(crate::mobile::CursorStyle::Arrow),
            mouse_down: Cell::new(false),
            pencil_hover: Cell::new(false),
            pencil_at: Cell::new(CGPoint::new(0.0, 0.0)),
            feedback: RefCell::new(None),
            reported: RefCell::new(None),
        });
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.setMultipleTouchEnabled(true);
        this.setOpaque(true);
        this.setBackgroundColor(Some(&UIColor::blackColor()));
        this.layer().addSublayer(&frame);
        this.addSubview(&cursor);
        // SAFETY: HostView implements `hover:` with the recognizer argument.
        let hover = unsafe {
            UIHoverGestureRecognizer::initWithTarget_action(
                UIHoverGestureRecognizer::alloc(mtm),
                Some(&this),
                Some(sel!(hover:)),
            )
        };
        this.addGestureRecognizer(&hover);
        for (action, kind) in [
            (sel!(wheel:), UIScrollTypeMask::Discrete),
            (sel!(scroll:), UIScrollTypeMask::Continuous),
        ] {
            // SAFETY: HostView implements both with the recognizer argument.
            let pan = unsafe {
                UIPanGestureRecognizer::initWithTarget_action(
                    UIPanGestureRecognizer::alloc(mtm),
                    Some(&this),
                    Some(action),
                )
            };
            pan.setAllowedScrollTypesMask(kind);
            // Scroll events only: touches keep their own path.
            pan.setAllowedTouchTypes(&NSArray::new());
            this.addGestureRecognizer(&pan);
        }
        let pencil = UIPencilInteraction::new(mtm);
        pencil.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        this.addInteraction(ProtocolObject::from_ref(&*pencil));
        if objc2::runtime::AnyClass::get(c"UICanvasFeedbackGenerator").is_some() {
            *this.ivars().feedback.borrow_mut() =
                Some(UICanvasFeedbackGenerator::feedbackGeneratorForView(&this));
        }
        Ok(this)
    }

    pub(crate) fn display_layer(&self) -> Retained<CALayer> {
        self.ivars().frame.clone()
    }

    /// The display composes the placement into a frame that fills the view;
    /// a new placement only moves the touch area.
    pub(crate) fn placed(&self) {
        self.report_layout();
    }
    fn fill_view(&self) {
        let bounds = self.bounds().size;
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.ivars().frame.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(bounds.width, bounds.height),
        ));
        CATransaction::commit();
    }
    /// Pixels map one to one onto the drawable.
    fn layout(&self) {
        let scale = self
            .window()
            .map_or(self.contentScaleFactor(), |window| window.screen().scale());
        self.setContentScaleFactor(scale);
        self.layer().setContentsScale(scale);
        self.ivars().frame.setContentsScale(scale);
        self.fill_view();
        let size = self.bounds().size;
        let pixels = |points: f64| (points * scale).round().max(0.0) as u32;
        if let Some(game) = self.ivars().game.upgrade() {
            game.resized(pixels(size.width), pixels(size.height));
            game.set_touch_scale(scale as f32);
        }
        self.report_layout();
    }
    /// Places the cursor's tip at a point in view pixels, or hides it.
    pub(crate) fn set_cursor(&self, point: Option<(f32, f32)>, style: crate::mobile::CursorStyle) {
        let cursor = &self.ivars().cursor;
        if self.ivars().cursor_style.replace(style) != style {
            set_cursor_image(cursor, style);
        }
        cursor.setHidden(point.is_none());
        if let Some((x, y)) = point {
            let scale = self.contentScaleFactor();
            let size = cursor.frame().size;
            // The arrow's tip sits inset in the symbol's box.
            let origin = CGPoint::new(f64::from(x) / scale - 4.0, f64::from(y) / scale - 2.0);
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            cursor.setFrame(CGRect::new(origin, size));
            CATransaction::commit();
        }
    }
    /// Tells the game's host where the frame and the screen's obstructions
    /// are, in the container's points, when that changed.
    fn report_layout(&self) {
        let (Some(game), Some(container)) = (self.ivars().game.upgrade(), self.superview()) else {
            return;
        };
        let scale = self.contentScaleFactor();
        let origin = self.frame().origin;
        let [x, y, width, height] = game.frame_rectangle();
        let bounds = container.bounds().size;
        let layout = Layout {
            width: bounds.width,
            height: bounds.height,
            game: Rect {
                x: origin.x + x / scale,
                y: origin.y + y / scale,
                width: width / scale,
                height: height / scale,
            },
            occlusion: occlusion(&container),
        };
        if self.ivars().reported.borrow().as_ref() != Some(&layout) {
            *self.ivars().reported.borrow_mut() = Some(layout.clone());
            game.notify(super::ViewEvent::Layout(layout));
        }
    }
    /// Whether the overlay takes key presses now.
    fn keyboard_claimed(&self) -> bool {
        self.superview()
            .and_then(|parent| parent.downcast::<GameContainer>().ok())
            .is_some_and(|container| container.keyboard() == Target::Overlay)
    }
    /// Makes the game the keyboard's target unless the overlay claims it.
    fn take_keyboard(&self) {
        if !self.isFirstResponder() && !self.keyboard_claimed() {
            self.becomeFirstResponder();
        }
    }
    fn scrolled(&self, recognizer: &UIPanGestureRecognizer, turn: fn(f32) -> WheelTurn) {
        let travel = recognizer.translationInView(Some(self)).y;
        recognizer.setTranslation_inView(CGPoint::new(0.0, 0.0), Some(self));
        if let Some(game) = self.ivars().game.upgrade() {
            game.mouse_wheel(turn(travel as f32));
        }
    }
    fn touches(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
        let Some(game) = self.ivars().game.upgrade() else {
            return;
        };
        let scale = self.contentScaleFactor();
        for touch in touches.iter() {
            if touch.r#type() == UITouchType::IndirectPointer {
                self.mouse_touch(&game, &touch, event);
                continue;
            }
            let key = Retained::as_ptr(&touch) as usize;
            let action = match touch.phase() {
                UITouchPhase::Began => TouchAction::Down,
                UITouchPhase::Moved | UITouchPhase::Stationary => TouchAction::Move,
                UITouchPhase::Ended => TouchAction::Up,
                UITouchPhase::Cancelled => TouchAction::Cancel,
                _ => continue,
            };
            let pointer = {
                let mut live = self.ivars().touches.borrow_mut();
                match live.iter().find(|(k, _)| *k == key) {
                    Some(&(_, pointer)) => pointer,
                    None => {
                        let pointer = self.ivars().next_pointer.get();
                        self.ivars().next_pointer.set(pointer.wrapping_add(1));
                        live.push((key, pointer));
                        pointer
                    }
                }
            };
            if matches!(action, TouchAction::Up | TouchAction::Cancel) {
                self.ivars().touches.borrow_mut().retain(|(k, _)| *k != key);
            }
            let at = touch.locationInView(Some(self));
            let (x, y) = ((at.x * scale) as f32, (at.y * scale) as f32);
            if touch.r#type() == UITouchType::Pencil {
                self.ivars().pencil_at.set(at);
                use crate::mobile::{PenButtons, PenTool};
                game.pen_touch(action, x, y, PenTool::Tip, PenButtons::default());
            } else {
                game.touch(pointer, action, x, y, touch.majorRadius() as f32);
            }
        }
    }
    /// A mouse or trackpad button is down, moved while down or lifted.
    fn mouse_touch(&self, game: &GameView, touch: &UITouch, event: Option<&UIEvent>) {
        let down = matches!(
            touch.phase(),
            UITouchPhase::Began | UITouchPhase::Moved | UITouchPhase::Stationary
        );
        self.ivars().mouse_down.set(down);
        let mask = event.map_or(UIEventButtonMask::empty(), |event| event.buttonMask());
        let held = |button| down && mask.contains(button);
        let mut buttons = MouseButtons {
            left: held(UIEventButtonMask::Primary),
            right: held(UIEventButtonMask::Secondary),
            // UIEventButtonMaskForButtonNumber(3).
            middle: held(UIEventButtonMask(1 << 2)),
        };
        // A press always holds something: a trackpad tap may name no button.
        buttons.left |= down && !buttons.any();
        let scale = self.contentScaleFactor();
        let at = touch.locationInView(Some(self));
        game.mouse_pointer((at.x * scale) as f32, (at.y * scale) as f32, buttons);
    }
    /// Hands a Pencil double tap or squeeze to the game view, with where the
    /// Pencil hovers, in points, when the system knows.
    fn pencil_shortcut(&self, squeeze: bool, at: Option<CGPoint>) {
        let mtm = self.mtm();
        let preferred = if squeeze {
            // SAFETY: a class property query on the main thread.
            let known: bool = unsafe {
                msg_send![class!(UIPencilInteraction), respondsToSelector: sel!(preferredSqueezeAction)]
            };
            known.then(|| UIPencilInteraction::preferredSqueezeAction(mtm))
        } else {
            Some(UIPencilInteraction::preferredTapAction(mtm))
        };
        if preferred == Some(UIPencilPreferredAction::Ignore) {
            return;
        }
        let Some(game) = self.ivars().game.upgrade() else {
            return;
        };
        if let Some(at) = at {
            self.ivars().pencil_at.set(at);
        }
        let scale = self.contentScaleFactor();
        let at = at.map(|at| ((at.x * scale) as f32, (at.y * scale) as f32));
        game.pen_shortcut(squeeze, at);
    }
    /// Plays Apple Pencil Pro's haptic where the Pencil was last seen: a
    /// light one as a choice moves, a firmer one as it completes.
    pub(crate) fn pencil_feedback(&self, completed: bool) {
        let feedback = self.ivars().feedback.borrow();
        let Some(feedback) = feedback.as_ref() else {
            return;
        };
        let at = self.ivars().pencil_at.get();
        if completed {
            feedback.pathCompletedAtLocation(at);
        } else {
            feedback.alignmentOccurredAtLocation(at);
        }
    }
    /// True when every press was a key the game takes.
    fn presses(&self, presses: &NSSet<UIPress>, down: bool) -> bool {
        let Some(game) = self.ivars().game.upgrade() else {
            return false;
        };
        let claimed = self.keyboard_claimed();
        let mut handled = true;
        for press in presses.iter() {
            match press
                .key(MainThreadMarker::from(self))
                .map(|key| key.keyCode().0)
            {
                Some(code) => handled &= game.key(code as i32, down, false, claimed),
                None => handled = false,
            }
        }
        handled
    }
}

/// The cursor symbol for a style: the arrow, or the arrow with a menu while
/// a pen's side button makes the tip click right.
fn cursor_image(style: crate::mobile::CursorStyle) -> *mut AnyObject {
    let name = match style {
        crate::mobile::CursorStyle::Arrow => "cursorarrow",
        crate::mobile::CursorStyle::Context => "contextualmenu.and.cursorarrow",
    };
    let name = NSString::from_str(name);
    // SAFETY: a UIKit class message on the main thread with a valid name.
    unsafe { msg_send![class!(UIImage), systemImageNamed: &*name] }
}

fn set_cursor_image(cursor: &UIView, style: crate::mobile::CursorStyle) {
    let image = cursor_image(style);
    // SAFETY: the cursor is a UIImageView; the image may be nil.
    unsafe {
        let _: () = msg_send![cursor, setImage: image];
        let _: () = msg_send![cursor, sizeToFit];
    }
}

/// The trackpad cursor: the system arrow symbol in white with a dark edge.
fn cursor_view() -> Retained<UIView> {
    // SAFETY: UIKit class messages on the main thread with valid arguments.
    unsafe {
        let image = cursor_image(crate::mobile::CursorStyle::Arrow);
        let view: Allocated<UIView> = msg_send![class!(UIImageView), alloc];
        let view: Retained<UIView> = msg_send![view, initWithImage: image];
        view.setTintColor(Some(&UIColor::whiteColor()));
        view.setUserInteractionEnabled(false);
        view.setHidden(true);
        let layer = view.layer();
        let black: *mut AnyObject = msg_send![&*UIColor::blackColor(), CGColor];
        let _: () = msg_send![&*layer, setShadowColor: black];
        let _: () = msg_send![&*layer, setShadowOpacity: 1.0f32];
        let _: () = msg_send![&*layer, setShadowRadius: 1.0f64];
        let _: () = msg_send![&*layer, setShadowOffset: CGSize::new(0.0, 0.0)];
        view
    }
}

/// The screen's obstructions in `view`'s points (AND-APP-16). iOS exposes
/// no housing geometry, so an iPhone's comes from its safe area; the screen
/// reports its corner radius.
fn occlusion(view: &UIView) -> Occlusion {
    let insets = view.safeAreaInsets();
    let Some(window) = view.window() else {
        return Occlusion::default();
    };
    let screen = window.screen();
    // SAFETY: UIKit messages on the main thread; the coordinate space and
    // the screen outlive these calls.
    unsafe {
        let device: *mut AnyObject = msg_send![class!(UIDevice), currentDevice];
        let idiom: isize = msg_send![device, userInterfaceIdiom];
        let fixed: *mut AnyObject = msg_send![&*screen, fixedCoordinateSpace];
        let portrait: CGRect = msg_send![fixed, bounds];
        let depth = insets.top.max(insets.left).max(insets.right);
        let cutouts = (idiom == 0)
            .then(|| crate::mobile::iphone_housing(portrait.size.width, depth))
            .flatten()
            .map(|housing| {
                let housing = CGRect::new(
                    CGPoint::new(housing.x, housing.y),
                    CGSize::new(housing.width, housing.height),
                );
                let r: CGRect = msg_send![view, convertRect: housing, fromCoordinateSpace: fixed];
                Rect {
                    x: r.origin.x,
                    y: r.origin.y,
                    width: r.size.width,
                    height: r.size.height,
                }
            });
        let responds: bool = msg_send![&*screen, respondsToSelector: sel!(_displayCornerRadius)];
        let corner_radius: f64 = if responds {
            msg_send![&*screen, _displayCornerRadius]
        } else {
            0.0
        };
        Occlusion {
            cutouts: cutouts.into_iter().collect(),
            corner_radius,
            gestures: Insets {
                bottom: insets.bottom,
                ..Insets::default()
            },
        }
    }
}

/// USB HID keyboard usages (`UIKeyboardHIDUsage`) to Win32 virtual keys and
/// set-1 scan codes.
pub(crate) fn key(code: i32) -> Option<(u32, u32)> {
    const LETTERS: [u32; 26] = [
        0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
    ];
    Some(match code {
        0x04..=0x1d => (0x41 + (code - 0x04) as u32, LETTERS[(code - 0x04) as usize]),
        0x1e..=0x26 => (0x31 + (code - 0x1e) as u32, (code - 0x1e + 2) as u32),
        0x27 => (0x30, 0x0b),
        0x28 => (0x0d, 0x1c),
        0x29 => (0x1b, 0x01),
        0x2a => (0x08, 0x0e),
        0x2b => (0x09, 0x0f),
        0x2c => (0x20, 0x39),
        0x2d => (0xbd, 0x0c),
        0x2e => (0xbb, 0x0d),
        0x2f => (0xdb, 0x1a),
        0x30 => (0xdd, 0x1b),
        0x31 => (0xdc, 0x2b),
        0x33 => (0xba, 0x27),
        0x34 => (0xde, 0x28),
        0x35 => (0xc0, 0x29),
        0x36 => (0xbc, 0x33),
        0x37 => (0xbe, 0x34),
        0x38 => (0xbf, 0x35),
        0x39 => (0x14, 0x3a),
        0x3a..=0x43 => (0x70 + (code - 0x3a) as u32, (code - 0x3a + 0x3b) as u32),
        0x44 => (0x7a, 0x57),
        0x45 => (0x7b, 0x58),
        0x46 => (0x2c, 0x137),
        0x47 => (0x91, 0x46),
        0x48 => (0x13, 0x45),
        0x49 => (0x2d, 0x152),
        0x4a => (0x24, 0x147),
        0x4b => (0x21, 0x149),
        0x4c => (0x2e, 0x153),
        0x4d => (0x23, 0x14f),
        0x4e => (0x22, 0x151),
        0x4f => (0x27, 0x14d),
        0x50 => (0x25, 0x14b),
        0x51 => (0x28, 0x150),
        0x52 => (0x26, 0x148),
        0x53 => return overlay_key(0x90),
        0x54 => return overlay_key(0x6f),
        0x55 => return overlay_key(0x6a),
        0x56 => return overlay_key(0x6d),
        0x57 => return overlay_key(0x6b),
        0x58 => return overlay_key(0x10d),
        0x59..=0x61 => return overlay_key(0x61 + (code - 0x59) as u32),
        0x62 => return overlay_key(0x60),
        0x63 => return overlay_key(0x6e),
        0x65 => return overlay_key(0x5d),
        0xe0 => (0x11, 0x1d),
        0xe1 => (0x10, 0x2a),
        0xe2 => (0x12, 0x38),
        0xe4 => (0x11, 0x11d),
        0xe5 => (0x10, 0x36),
        0xe6 => (0x12, 0x138),
        _ => return None,
    })
}

pub struct ContainerState {
    router: Arc<Mutex<Router>>,
    webview: Retained<UIView>,
    game: RefCell<Option<Retained<HostView>>>,
    edge_swipes: [Retained<UIScreenEdgePanGestureRecognizer>; 2],
    launcher_back: Cell<bool>,
    on_edge_swipe: Box<dyn Fn(&'static str)>,
}

define_class!(
    /// The host's webview and the game view below it, sharing the host's
    /// content area. Each new touch goes to the game unless the overlay
    /// claims its point; UIKit keeps that target for the touch's lifetime.
    #[unsafe(super(UIView, UIResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ContainerState]
    pub struct GameContainer;
    unsafe impl NSObjectProtocol for GameContainer {}
    unsafe impl UIGestureRecognizerDelegate for GameContainer {
        #[unsafe(method(gestureRecognizer:shouldReceiveTouch:))]
        fn gesture_recognizer_should_receive_touch(
            &self,
            _: &UIGestureRecognizer,
            touch: &UITouch,
        ) -> bool {
            // Leave the home indicator and the app-switching strip to UIKit.
            touch.locationInView(Some(self)).y
                < self.bounds().size.height - self.safeAreaInsets().bottom
        }
    }
    impl GameContainer {
        #[unsafe(method(edgeSwipe:))]
        fn edge_swipe(&self, gesture: &UIScreenEdgePanGestureRecognizer) {
            if gesture.state() == UIGestureRecognizerState::Ended {
                let side = if gesture.edges().contains(UIRectEdge::Left) {
                    "left"
                } else {
                    "right"
                };
                (self.ivars().on_edge_swipe)(side);
            }
        }
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            unsafe { let _: () = msg_send![super(self), layoutSubviews]; }
            self.place_game();
        }
        #[unsafe(method(safeAreaInsetsDidChange))]
        fn safe_area_insets_did_change(&self) {
            unsafe { let _: () = msg_send![super(self), safeAreaInsetsDidChange]; }
            self.setNeedsLayout();
        }
        #[unsafe(method_id(hitTest:withEvent:))]
        fn hit_test(&self, point: CGPoint, event: Option<&UIEvent>) -> Option<Retained<UIView>> {
            let hit: Option<Retained<UIView>> =
                unsafe { msg_send![super(self), hitTest: point, withEvent: event] };
            let game = self.ivars().game.borrow();
            match game.as_ref().filter(|_| hit.is_some()) {
                Some(game) => match self.ivars().router.lock().unwrap().input().target_at(point.x, point.y) {
                    Target::Overlay => hit,
                    Target::Game => Some(game.clone().into_super()),
                },
                None => hit,
            }
        }
    }
);

impl GameContainer {
    /// Moves the host's webview into a full-size container in its place.
    pub fn new(
        webview: &UIView,
        router: Arc<Mutex<Router>>,
        on_edge_swipe: impl Fn(&'static str) + 'static,
    ) -> Result<Retained<Self>, String> {
        let mtm = MainThreadMarker::new().ok_or("the container must run on the main thread")?;
        let parent = webview.superview().ok_or("the webview has no parent")?;
        let this = Self::alloc(mtm).set_ivars(ContainerState {
            router,
            webview: webview.retain(),
            game: RefCell::new(None),
            edge_swipes: [UIRectEdge::Left, UIRectEdge::Right].map(|edge| {
                let swipe = UIScreenEdgePanGestureRecognizer::new(mtm);
                swipe.setEdges(edge);
                swipe.setEnabled(false);
                // Recognized swipes never begin a mouse gesture or a WebView tap.
                swipe.setDelaysTouchesBegan(true);
                swipe
            }),
            launcher_back: Cell::new(false),
            on_edge_swipe: Box::new(on_edge_swipe),
        });
        let view: Retained<Self> =
            unsafe { msg_send![super(this), initWithFrame: parent.bounds()] };
        let mask = UIViewAutoresizing::FlexibleWidth | UIViewAutoresizing::FlexibleHeight;
        view.setAutoresizingMask(mask);
        view.setBackgroundColor(Some(&UIColor::blackColor()));
        parent.addSubview(&view);
        webview.removeFromSuperview();
        view.addSubview(webview);
        webview.setFrame(view.bounds());
        webview.setAutoresizingMask(mask);
        webview.setOpaque(false);
        webview.setBackgroundColor(Some(&UIColor::clearColor()));
        for swipe in &view.ivars().edge_swipes {
            // SAFETY: GameContainer implements this selector with the recognizer argument.
            unsafe {
                swipe.addTarget_action(&view, sel!(edgeSwipe:));
            }
            swipe.setDelegate(Some(ProtocolObject::from_ref(&*view)));
            view.addGestureRecognizer(swipe);
        }
        Ok(view)
    }

    /// Hides the webview over a running game while the overlay draws
    /// nothing, taking it out of the composition.
    pub fn set_overlay_visible(&self, visible: bool) {
        let game = self.ivars().game.borrow().is_some();
        self.ivars().webview.setHidden(game && !visible);
    }

    fn keyboard(&self) -> Target {
        self.ivars().router.lock().unwrap().keyboard()
    }

    /// Gives the hardware keyboard to whoever the overlay's claim names, as
    /// on macOS. Without a game the webview keeps it.
    pub fn focus_keyboard(&self) {
        let game = self.ivars().game.borrow().clone();
        let Some(game) = game else {
            return;
        };
        match self.keyboard() {
            Target::Game => game.take_keyboard(),
            Target::Overlay if game.isFirstResponder() => {
                self.ivars().webview.becomeFirstResponder();
            }
            Target::Overlay => {}
        }
    }

    /// Outside play, only the leading edge goes back, and only with a destination.
    pub fn set_launcher_back(&self, enabled: bool) {
        self.ivars().launcher_back.set(enabled);
        self.update_edge_swipes(self.ivars().game.borrow().is_some());
    }

    fn update_edge_swipes(&self, playing: bool) {
        let [left, right] = &self.ivars().edge_swipes;
        left.setEnabled(playing || self.ivars().launcher_back.get());
        right.setEnabled(playing);
    }

    /// Mounts the game view below the webview, or removes the finished one.
    pub fn set_game(&self, game: Option<&GameView>) {
        if let Some(old) = self.ivars().game.borrow_mut().take() {
            old.removeFromSuperview();
        }
        self.ivars().webview.setHidden(false);
        let host = game.and_then(|game| game.host.borrow().clone());
        self.update_edge_swipes(host.is_some());
        let Some(host) = host else {
            return;
        };
        self.insertSubview_belowSubview(&host, &self.ivars().webview);
        host.becomeFirstResponder();
        *self.ivars().game.borrow_mut() = Some(host);
        self.place_game();
    }

    /// The game view takes the largest centred area no cutout reaches.
    fn place_game(&self) {
        if let Some(game) = self.ivars().game.borrow().as_ref() {
            let size = self.bounds().size;
            let area = occlusion(self).content(size.width, size.height);
            let frame = CGRect::new(
                CGPoint::new(area.x, area.y),
                CGSize::new(area.width, area.height),
            );
            if game.frame() != frame {
                game.setFrame(frame);
            }
        }
    }
}
