//! Game and overlay views sharing one AppKit content area.
use super::*;
use crate::overlay::{PointerId, Router, Target};
use objc2::{Message, rc::Weak};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use std::sync::{Mutex, PoisonError, TryLockError};

/// Main-thread shadow cache of [`Router`] so high-frequency `hitTest:` hover
/// and move queries never block when a Tauri IPC thread holds the router mutex.
struct HitTestCache {
    snapshot: Router,
    revision: u64,
}

impl HitTestCache {
    fn new(router: &Mutex<Router>) -> Self {
        let guard = router.lock().unwrap_or_else(PoisonError::into_inner);
        Self {
            revision: guard.revision(),
            snapshot: guard.clone(),
        }
    }

    fn sync(&mut self, router: &Router) {
        let rev = router.revision();
        if self.revision != rev {
            self.snapshot.clone_from(router);
            self.revision = rev;
        }
    }

    fn route(
        &mut self,
        router: &Mutex<Router>,
        pointer: PointerId,
        x: f64,
        y: f64,
        blocking: bool,
    ) -> Target {
        match router.try_lock() {
            Ok(guard) => {
                self.sync(&guard);
                guard.moved(pointer, x, y)
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                let guard = poisoned.into_inner();
                self.sync(&guard);
                guard.moved(pointer, x, y)
            }
            Err(TryLockError::WouldBlock) => {
                if blocking {
                    let guard = router.lock().unwrap_or_else(PoisonError::into_inner);
                    self.sync(&guard);
                    guard.moved(pointer, x, y)
                } else {
                    self.snapshot.moved(pointer, x, y)
                }
            }
        }
    }
}

pub struct ContainerState {
    router: Arc<Mutex<Router>>,
    hit_cache: RefCell<HitTestCache>,
    webview: Retained<NSView>,
    game: RefCell<Option<Retained<GameView>>>,
    monitor: RefCell<Option<Retained<AnyObject>>>,
    window_frame: Cell<Option<NSRect>>,
    canvas: Cell<Option<(u32, u32, bool)>>,
    /// Whether the window follows the game's canvas; a game not shown yet
    /// leaves it as it is.
    fitting: Cell<bool>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ContainerState]
    pub struct GameContainer;
    unsafe impl NSObjectProtocol for GameContainer {}
    impl GameContainer {
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            let hit: Option<Retained<NSView>> = unsafe { msg_send![super(self), hitTest: point] };
            let game = self.ivars().game.borrow();
            if let (Some(game), Some(hit_view)) = (game.as_ref(), hit.as_ref()) {
                // Lock-free fast path: when the overlay webview is hidden (the
                // common gameplay case), super hitTest already resolved to the
                // game view, so both Target branches return `game`.
                if std::ptr::eq(
                    Retained::as_ptr(hit_view),
                    Retained::as_ptr(game).cast::<NSView>(),
                ) {
                    hit
                } else {
                    let local =
                        self.convertPoint_fromView(point, unsafe { self.superview() }.as_deref());
                    let current = NSApplication::sharedApplication(self.mtm()).currentEvent();
                    let is_press = current.as_ref().is_some_and(|event| {
                        matches!(
                            event.r#type(),
                            NSEventType::LeftMouseDown
                                | NSEventType::RightMouseDown
                                | NSEventType::OtherMouseDown
                        )
                    });
                    let pointer = current
                        .filter(|event| {
                            matches!(
                                event.r#type(),
                                NSEventType::LeftMouseDown
                                    | NSEventType::RightMouseDown
                                    | NSEventType::OtherMouseDown
                                    | NSEventType::LeftMouseDragged
                                    | NSEventType::RightMouseDragged
                                    | NSEventType::OtherMouseDragged
                            )
                        })
                        .map_or(0, |event| event.buttonNumber() as u64);
                    match self.ivars().hit_cache.borrow_mut().route(
                        &self.ivars().router,
                        pointer,
                        local.x,
                        self.bounds().size.height - local.y,
                        is_press,
                    ) {
                        Target::Overlay => hit,
                        Target::Game => Some(game.clone().into_super()),
                    }
                }
            } else {
                hit
            }
        }
    }
);

impl GameContainer {
    /// Move the host's existing webview into a full-size container, preserving contentView.
    pub fn new(webview: &NSView, router: Arc<Mutex<Router>>) -> Result<Retained<Self>, String> {
        let mtm = MainThreadMarker::new().ok_or("the container must run on the main thread")?;
        let parent = unsafe { webview.superview() }.ok_or("the webview has no parent")?;
        let hit_cache = RefCell::new(HitTestCache::new(&router));
        let this = Self::alloc(mtm).set_ivars(ContainerState {
            router,
            hit_cache,
            webview: webview.retain(),
            game: RefCell::new(None),
            monitor: RefCell::new(None),
            window_frame: Cell::new(None),
            canvas: Cell::new(None),
            fitting: Cell::new(false),
        });
        let view: Retained<Self> =
            unsafe { msg_send![super(this), initWithFrame: parent.bounds()] };
        let mask = NSAutoresizingMaskOptions::ViewWidthSizable
            | NSAutoresizingMaskOptions::ViewHeightSizable;
        view.setAutoresizingMask(mask);
        parent.addSubview(&view);
        webview.removeFromSuperview();
        view.addSubview(webview);
        webview.setFrame(view.bounds());
        webview.setAutoresizingMask(mask);
        // AppKit keeps the mouse responder after the down hit test. Observe
        // down/up here so Router sees the release even without another hitTest:.
        let weak = Weak::from_retained(&view);
        let block = block2::RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| {
            let event_ref = unsafe { event.as_ref() };
            if let Some(view) = weak.load()
                && event_ref.window(mtm) == view.window()
            {
                let point = view.convertPoint_fromView(event_ref.locationInWindow(), None);
                let (x, y) = (point.x, view.bounds().size.height - point.y);
                let mut router = view
                    .ivars()
                    .router
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let pointer = event_ref.buttonNumber() as u64;
                match event_ref.r#type() {
                    NSEventType::LeftMouseDown
                    | NSEventType::RightMouseDown
                    | NSEventType::OtherMouseDown => {
                        router.down(pointer, x, y);
                    }
                    NSEventType::LeftMouseUp
                    | NSEventType::RightMouseUp
                    | NSEventType::OtherMouseUp => {
                        router.up(pointer, x, y);
                    }
                    _ => unreachable!(),
                }
                view.ivars().hit_cache.borrow_mut().sync(&router);
            }
            event.as_ptr()
        });
        *view.ivars().monitor.borrow_mut() = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::LeftMouseDown
                    | NSEventMask::LeftMouseUp
                    | NSEventMask::RightMouseDown
                    | NSEventMask::RightMouseUp
                    | NSEventMask::OtherMouseDown
                    | NSEventMask::OtherMouseUp,
                &block,
            )
        };
        Ok(view)
    }

    pub(super) fn overlay_wants_keyboard(&self) -> bool {
        self.ivars()
            .router
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keyboard()
            == Target::Overlay
    }

    /// Hides the webview over a running game while the overlay draws nothing,
    /// taking it out of the window's composition.
    pub fn set_overlay_visible(&self, visible: bool) {
        let game = self.ivars().game.borrow().is_some();
        self.ivars().webview.setHidden(game && !visible);
    }

    /// Mount below the webview, or remove the completed game's view. A game
    /// not `shown` yet leaves the window's size until [`Self::show_game`].
    pub fn set_game(&self, game: Option<&GameView>, shown: bool) {
        if let Some(old) = self.ivars().game.borrow_mut().take() {
            old.removeFromSuperview();
        }
        self.ivars().webview.setHidden(false);
        let window = self.window().unwrap();
        if let Some(frame) = self.ivars().window_frame.take()
            && !window.styleMask().contains(NSWindowStyleMask::FullScreen)
        {
            window.setFrame_display(frame, true);
        }
        self.ivars().canvas.set(None);
        if let Some(game) = game {
            self.ivars().window_frame.set(Some(window.frame()));
            game.setFrame(self.bounds());
            game.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            self.addSubview_positioned_relativeTo(
                game,
                NSWindowOrderingMode::Below,
                Some(&self.ivars().webview),
            );
            *self.ivars().game.borrow_mut() = Some(game.retain());
            self.ivars().fitting.set(shown);
            self.fit_canvas(game.canvas_size());
        }
    }

    /// The window follows the mounted game's canvas from now on.
    pub fn show_game(&self) {
        self.ivars().fitting.set(true);
        let canvas = self
            .ivars()
            .game
            .borrow()
            .as_ref()
            .map(|game| game.canvas_size());
        if let Some(canvas) = canvas {
            self.fit_canvas(canvas);
        }
    }

    pub(super) fn fit_canvas(&self, canvas: (u32, u32)) {
        if !self.ivars().fitting.get() || canvas.0 == 0 || canvas.1 == 0 {
            return;
        }
        let window = self.window().unwrap();
        // The launcher changes title bar style after mounting the game.
        let full_content = window
            .styleMask()
            .contains(NSWindowStyleMask::FullSizeContentView);
        let key = (canvas.0, canvas.1, full_content);
        if window.styleMask().contains(NSWindowStyleMask::FullScreen)
            || self.ivars().canvas.get() == Some(key)
        {
            return;
        }
        self.ivars().canvas.set(Some(key));
        let size = window
            .contentRectForFrameRect(self.ivars().window_frame.get().unwrap())
            .size;
        let minimum = window.contentMinSize();
        let (width, height) = (f64::from(canvas.0), f64::from(canvas.1));
        let scale = (size.width / width)
            .min(size.height / height)
            .max(minimum.width / width)
            .max(minimum.height / height);
        window.setContentSize(NSSize::new(width * scale, height * scale));
    }
}

impl Drop for ContainerState {
    fn drop(&mut self) {
        if let Some(monitor) = self.monitor.get_mut().take() {
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{OverlayInput, Rect};

    // spec: HOST-OVL-2, HOST-OVL-3
    #[test]
    fn hit_test_cache_never_blocks_hover_under_router_contention() {
        let initial = OverlayInput {
            regions: vec![Rect {
                x: 10.0,
                y: 10.0,
                width: 40.0,
                height: 20.0,
            }],
            visible: true,
            ..Default::default()
        };
        let router = Arc::new(Mutex::new(Router::new(initial)));
        let mut cache = HitTestCache::new(&router);

        // Uncontended hover routes accurately and keeps the snapshot synced.
        assert_eq!(cache.route(&router, 0, 20.0, 20.0, false), Target::Overlay);
        assert_eq!(cache.route(&router, 0, 200.0, 200.0, false), Target::Game);

        // Simulate a Tauri IPC thread holding the router mutex during an update:
        // non-blocking hover hit-tests must return immediately using the cached snapshot.
        let mut guard = router.lock().unwrap();
        assert_eq!(cache.route(&router, 0, 20.0, 20.0, false), Target::Overlay);
        assert_eq!(cache.route(&router, 0, 200.0, 200.0, false), Target::Game);

        // IPC publishes a modal overlay and releases the mutex.
        guard.set_input(OverlayInput::exclusive());
        drop(guard);

        // Next hit-test immediately observes the new revision.
        assert_eq!(
            cache.route(&router, 0, 200.0, 200.0, false),
            Target::Overlay
        );

        // Press capture stays synced in the cache even if contended during drag.
        {
            let mut guard = router.lock().unwrap();
            guard.set_input(OverlayInput::default());
            assert_eq!(guard.down(1, 200.0, 200.0), Target::Game);
            cache.sync(&guard);
            guard.set_input(OverlayInput::exclusive());
            // Still holding the lock: dragged pointer 1 keeps its Game capture.
            assert_eq!(cache.route(&router, 1, 20.0, 20.0, false), Target::Game);
        }
    }
}
