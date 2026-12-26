//! The window's title bar while the game screen is shown (macOS).
//!
//! The library draws under a transparent title bar. Over a game that strip
//! covers the game's top edge and leaves nothing to drag the window by, so
//! the game screen gets an opaque title bar with the game's title and the
//! pause button, which then never covers the game. Full screen hides the bar
//! until the pointer reaches the top of the screen.
//!
//! The window itself stays opaque on every screen: a transparent window is
//! blended with the desktop behind it, and WindowServer redid that for every
//! game frame (about half a core for AQUA's title screen) and kept the GPU
//! awake over an idle library. Only the webview is transparent, for the game
//! overlay; the library paints its own background.
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, NSObject},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationPresentationOptions as Presentation, NSButton, NSColor, NSImage,
    NSLayoutAttribute, NSTitlebarAccessoryViewController, NSWindow, NSWindowButton,
    NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{
    NSArgumentDomain, NSMutableCopying, NSNumber, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSUserDefaults, ns_string,
};
use std::cell::RefCell;
use tauri::{Manager, WebviewWindow};

define_class!(
    /// Emits the same `pause` event as the ⌘. menu item.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = tauri::AppHandle]
    struct PauseTarget;
    unsafe impl NSObjectProtocol for PauseTarget {}
    impl PauseTarget {
        #[unsafe(method(pause:))]
        fn pause(&self, _sender: &AnyObject) {
            crate::game::pause(self.ivars());
        }
    }
);

type Accessory = (
    Retained<NSTitlebarAccessoryViewController>,
    Retained<PauseTarget>,
);

thread_local! {
    static PAUSE: RefCell<Option<Accessory>> = const { RefCell::new(None) };
}

/// Makes the main window opaque from launch and enables native ProMotion
/// refresh rates in its WKWebView; the config's `transparent` is for the webview.
pub fn setup(app: &tauri::App) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window("main") {
        // A persistent menu bar prevents AppKit from revealing the title bar
        // on hover. Override it for this process only, preserving launch arguments.
        let defaults = NSUserDefaults::standardUserDefaults();
        let domain = unsafe { NSArgumentDomain };
        let args = defaults.volatileDomainForName(domain).mutableCopy();
        args.insert(
            ns_string!("AppleMenuBarVisibleInFullscreen"),
            &NSNumber::new_bool(false),
        );
        // SAFETY: the domain contains property lists keyed by NSString.
        unsafe { defaults.setVolatileDomain_forName(&args, domain) };

        let native = window.ns_window()?;
        // SAFETY: Tauri keeps the NSWindow alive while its WebviewWindow exists.
        paint(unsafe { &*native.cast::<NSWindow>() }, false);
        enable_high_refresh_rate(&window);
    }
    Ok(())
}

/// Disables WebKit's default 60fps rendering cap on ProMotion displays so
/// `requestAnimationFrame`, scrolling, and gestures run at the native refresh
/// rate. Every private selector is checked via `respondsToSelector:` so newer
/// macOS builds where WebKit manages ProMotion natively remain a safe no-op.
fn enable_high_refresh_rate(window: &WebviewWindow) {
    let _ = window.with_webview(|webview| {
        // SAFETY: `webview.inner()` is Tauri's main-thread `WKWebView`, and each
        // private WebKit selector is guarded with `respondsToSelector:` first.
        unsafe {
            let wk: *mut AnyObject = webview.inner().cast();
            if wk.is_null() {
                return;
            }
            let config: *mut AnyObject = msg_send![wk, configuration];
            if config.is_null() {
                return;
            }
            let prefs: *mut AnyObject = msg_send![config, preferences];
            if prefs.is_null() {
                return;
            }
            let set_sel = sel!(_setEnabled:forFeature:);
            let can_set: bool = msg_send![prefs, respondsToSelector: set_sel];
            if !can_set {
                return;
            }
            let features_sel = sel!(_features);
            let prefs_class: *const AnyClass = msg_send![prefs, class];
            let features: *mut AnyObject = if !prefs_class.is_null() && {
                let ok: bool = msg_send![prefs_class, respondsToSelector: features_sel];
                ok
            } {
                msg_send![prefs_class, _features]
            } else {
                let ok: bool = msg_send![prefs, respondsToSelector: features_sel];
                if !ok {
                    return;
                }
                msg_send![prefs, _features]
            };
            if features.is_null() {
                return;
            }
            let count: usize = msg_send![features, count];
            let target = ns_string!("PreferPageRenderingUpdatesNear60FPSEnabled");
            for i in 0..count {
                let feature: *mut AnyObject = msg_send![features, objectAtIndex: i];
                if feature.is_null() {
                    continue;
                }
                let has_key: bool = msg_send![feature, respondsToSelector: sel!(key)];
                if !has_key {
                    continue;
                }
                let key: *mut AnyObject = msg_send![feature, key];
                if key.is_null() {
                    continue;
                }
                let matches: bool = msg_send![key, isEqualToString: target];
                if matches {
                    let _: () = msg_send![prefs, _setEnabled: Bool::NO, forFeature: feature];
                    break;
                }
            }
        }
    });
}

fn paint(native: &NSWindow, game: bool) {
    native.setOpaque(true);
    let background = if game {
        NSColor::blackColor()
    } else {
        NSColor::windowBackgroundColor()
    };
    native.setBackgroundColor(Some(&background));
}

/// On macOS 27 auto-hide can leave both bars over the game. Reveal them at
/// the top edge and keep them accessible while the pointer crosses the title bar.
pub fn update_full_screen_bars(window: &NSWindow) {
    if !window.styleMask().contains(NSWindowStyleMask::FullScreen) {
        return;
    }
    let app = NSApplication::sharedApplication(window.mtm());
    let options = app.presentationOptions();
    if !options.contains(Presentation::FullScreen) {
        return;
    }
    let hidden = options.contains(Presentation::HideMenuBar);
    let mouse = window.mouseLocationOutsideOfEventStream();
    let size = window.frame().size;
    let depth = if hidden {
        1.0
    } else {
        window
            .standardWindowButton(NSWindowButton::CloseButton)
            .and_then(|button| button.window())
            .filter(|bar| **bar != *window)
            .map_or(1.0, |bar| bar.frame().size.height)
    };
    let reveal = (0.0..size.width).contains(&mouse.x) && mouse.y >= size.height - depth;

    // AppKit requires HideDock together with HideMenuBar.
    let auto = Presentation::AutoHideMenuBar | Presentation::AutoHideDock;
    let hide = Presentation::HideMenuBar | Presentation::HideDock;
    if reveal && hidden {
        app.setPresentationOptions((options - hide) | auto);
    } else if !reveal && !hidden {
        app.setPresentationOptions((options - auto) | hide);
    }
}

/// `title` is the game's while the game screen is shown, null after it.
#[tauri::command]
pub fn set_title_bar(window: WebviewWindow, title: Option<String>) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the title bar changes on the main thread")?;
    let native = window.ns_window().map_err(|e| e.to_string())?;
    // SAFETY: Tauri keeps the NSWindow alive while its WebviewWindow exists.
    let native = unsafe { &*native.cast::<NSWindow>() };
    let game = title.is_some();
    let mut mask = native.styleMask();
    mask.set(NSWindowStyleMask::FullSizeContentView, !game);
    native.setStyleMask(mask);
    native.setTitlebarAppearsTransparent(!game);
    paint(native, game);
    native.setTitleVisibility(if game {
        NSWindowTitleVisibility::Visible
    } else {
        NSWindowTitleVisibility::Hidden
    });
    let name = window.app_handle().package_info().name.clone();
    window
        .set_title(title.as_deref().unwrap_or(&name))
        .map_err(|e| e.to_string())?;
    PAUSE.with_borrow_mut(|pause| {
        if let Some((accessory, _)) = pause.take() {
            accessory.removeFromParentViewController();
        }
        if !game {
            return;
        }
        let Some(image) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            ns_string!("pause.fill"),
            Some(ns_string!("暂停")),
        ) else {
            return;
        };
        let target = PauseTarget::alloc(mtm).set_ivars(window.app_handle().clone());
        let target: Retained<PauseTarget> = unsafe { msg_send![super(target), init] };
        // SAFETY: the target is retained with the accessory, as long as the button.
        let button = unsafe {
            NSButton::buttonWithImage_target_action(&image, Some(&target), Some(sel!(pause:)), mtm)
        };
        button.setBordered(false);
        button.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(40.0, 28.0)));
        let accessory = NSTitlebarAccessoryViewController::new(mtm);
        accessory.setView(&button);
        accessory.setLayoutAttribute(NSLayoutAttribute::Right);
        native.addTitlebarAccessoryViewController(&accessory);
        *pause = Some((accessory, target));
    });
    Ok(())
}
