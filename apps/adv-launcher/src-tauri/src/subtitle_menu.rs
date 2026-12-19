//! Native edit menus receive only the available actions, never the selection.
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

#[derive(Deserialize, Serialize)]
pub struct Item {
    action: String,
    title: String,
}

pub fn dispatch(app: &AppHandle, action: &str) {
    let _ = app.emit_to("main", "subtitle-menu", action);
}

#[cfg(target_vendor = "apple")]
static ITEMS: std::sync::OnceLock<std::sync::Mutex<Vec<Item>>> = std::sync::OnceLock::new();

#[cfg(target_vendor = "apple")]
#[tauri::command]
pub fn set_subtitle_menu(items: Vec<Item>) -> bool {
    let Some(menu) = ITEMS.get() else {
        return false;
    };
    *menu.lock().unwrap() = items;
    true
}

#[cfg(target_os = "ios")]
pub fn install(webview: &objc2_ui_kit::UIView, app: AppHandle) {
    use objc2::{class, ffi, msg_send, runtime::ProtocolObject, sel};
    use objc2_ui_kit::{UIMenuBuilder, UIView};

    // WebKit may stop menu construction at the web view. Add the public
    // responder method only to Wry's subclass, never to WKWebView itself.
    let class = webview.class();
    let parent = class!(WKWebView);
    if class.superclass() != Some(parent) {
        return;
    }
    let main = std::ptr::from_ref(webview);
    let block = block2::RcBlock::new(
        move |view: &UIView, builder: &ProtocolObject<dyn UIMenuBuilder>| {
            unsafe {
                let _: () = msg_send![super(view, parent), buildMenuWithBuilder: builder];
            }
            if std::ptr::eq(view, main) {
                build(&app, builder);
            }
        },
    );
    // The runtime copies the block. class_addMethod preserves any existing
    // implementation and the HUD then keeps its fallback.
    unsafe {
        let imp = ffi::imp_implementationWithBlock(block2::RcBlock::as_ptr(&block).cast());
        if !ffi::class_addMethod(
            std::ptr::from_ref(class).cast_mut(),
            sel!(buildMenuWithBuilder:),
            imp,
            c"v@:@".as_ptr(),
        )
        .as_bool()
        {
            ffi::imp_removeBlock(imp);
            return;
        }
    }
    ITEMS.get_or_init(Default::default);
}

#[cfg(target_os = "ios")]
fn build(
    app: &AppHandle,
    builder: &objc2::runtime::ProtocolObject<dyn objc2_ui_kit::UIMenuBuilder>,
) {
    use objc2::{MainThreadMarker, rc::Retained};
    use objc2_foundation::{NSArray, NSString};
    use objc2_ui_kit::{
        UIAction, UIMenu, UIMenuBuilder, UIMenuElement, UIMenuOptions, UIMenuRoot,
        UIMenuStandardEdit, UIMenuSystem,
    };
    let mtm = MainThreadMarker::new().unwrap();
    let items = ITEMS.get().unwrap().lock().unwrap();
    if items.is_empty() || builder.system() != UIMenuSystem::contextSystem(mtm) {
        return;
    }
    let mut actions: Vec<Retained<UIMenuElement>> = Vec::with_capacity(items.len());
    for item in items.iter() {
        let app = app.clone();
        let action = item.action.clone();
        let handler =
            block2::RcBlock::new(move |_: std::ptr::NonNull<UIAction>| dispatch(&app, &action));
        // UIKit copies the block when it creates the action.
        let entry = unsafe {
            UIAction::actionWithTitle_image_identifier_handler(
                &NSString::from_str(&item.title),
                None,
                None,
                block2::RcBlock::as_ptr(&handler),
                mtm,
            )
            .into_super()
        };
        actions.push(entry);
    }
    let group = UIMenu::menuWithTitle_image_identifier_options_children(
        &NSString::new(),
        None,
        None,
        UIMenuOptions::DisplayInline,
        &NSArray::from_retained_slice(&actions),
        mtm,
    );
    let edit = unsafe { UIMenuStandardEdit };
    if builder.menuForIdentifier(edit).is_some() {
        builder.insertSiblingMenu_afterMenuForIdentifier(&group, edit);
    } else {
        builder.insertChildMenu_atEndOfMenuForIdentifier(&group, unsafe { UIMenuRoot });
    }
}

#[cfg(target_os = "macos")]
pub mod mac {
    use super::*;
    use objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::{NSObject, ProtocolObject},
        sel,
    };
    use objc2_app_kit::{
        NSMenu, NSMenuDidBeginTrackingNotification, NSMenuItem, NSUserInterfaceItemIdentification,
    };
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol, NSString};

    define_class!(
        #[unsafe(super = NSObject)]
        #[thread_kind = MainThreadOnly]
        #[ivars = AppHandle]
        struct SubtitleMenuTarget;
        unsafe impl NSObjectProtocol for SubtitleMenuTarget {}
        impl SubtitleMenuTarget {
            #[unsafe(method(pickSubtitleAction:))]
            fn pick(&self, sender: &NSMenuItem) {
                if let Some(action) = sender.representedObject().and_then(|id| id.downcast::<NSString>().ok()) {
                    dispatch(self.ivars(), &action.to_string());
                }
            }
        }
    );

    pub fn observe(
        center: &NSNotificationCenter,
        app: AppHandle,
        mtm: MainThreadMarker,
    ) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
        let target = SubtitleMenuTarget::alloc(mtm).set_ivars(app);
        let target: Retained<SubtitleMenuTarget> = unsafe { msg_send![super(target), init] };
        let actions = ITEMS.get_or_init(Default::default);
        let block = block2::RcBlock::new(move |note: std::ptr::NonNull<NSNotification>| {
            let items = actions.lock().unwrap();
            if items.is_empty() {
                return;
            }
            let Some(menu) =
                unsafe { note.as_ref().object() }.and_then(|obj| obj.downcast::<NSMenu>().ok())
            else {
                return;
            };
            // Only extend WebKit's text menu, never the application or guest menus.
            if !menu.itemArray().iter().any(|item| {
                item.identifier().is_some_and(|id| {
                    *id == *objc2_foundation::ns_string!("WKMenuItemIdentifierCopy")
                })
            }) {
                return;
            }
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            for item in items.iter() {
                // The observer retains the target for the lifetime of the main window.
                unsafe {
                    let entry = menu.addItemWithTitle_action_keyEquivalent(
                        &NSString::from_str(&item.title),
                        Some(sel!(pickSubtitleAction:)),
                        &NSString::new(),
                    );
                    entry.setRepresentedObject(Some(&NSString::from_str(&item.action)));
                    entry.setTarget(Some(&target));
                }
            }
        });
        unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSMenuDidBeginTrackingNotification),
                None,
                None,
                &block,
            )
        }
    }
}
