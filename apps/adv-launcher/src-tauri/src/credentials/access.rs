//! One owner check per explicit disclosure. Normal service requests never
//! enter this module. Clipboard-only requests return no secret to the webview.
use tauri::AppHandle;

#[cfg(mobile)]
pub(crate) async fn authorize(app: &AppHandle, reason: &str) -> bool {
    use tauri_plugin_storage::StorageExt;
    app.storage().authorize_credential(reason).await.is_ok()
}

#[cfg(mobile)]
pub(crate) async fn copy(app: &AppHandle, text: &str) -> bool {
    use tauri_plugin_storage::StorageExt;
    app.storage().copy_credential(text).await.is_ok()
}

#[cfg(target_os = "macos")]
#[link(name = "LocalAuthentication", kind = "framework")]
unsafe extern "C" {}

#[cfg(target_os = "macos")]
pub(crate) async fn authorize(_: &AppHandle, reason: &str) -> bool {
    use objc2::{
        class, msg_send,
        rc::Retained,
        runtime::{AnyObject, Bool},
    };
    use objc2_foundation::NSString;
    use std::sync::Mutex;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    // SAFETY: LAPolicyDeviceOwnerAuthentication accepts Touch ID or the
    // account password. LocalAuthentication copies the BOOL, NSError* block.
    unsafe {
        let context: Retained<AnyObject> = msg_send![class!(LAContext), new];
        let reply = block2::RcBlock::new(move |ok: Bool, _: *mut AnyObject| {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(ok.as_bool());
            }
        });
        let _: () = msg_send![&*context, evaluatePolicy: 2isize,
            localizedReason: &*NSString::from_str(reason), reply: &*reply];
    }
    rx.await.unwrap_or(false)
}

#[cfg(target_os = "macos")]
pub(crate) async fn copy(app: &AppHandle, text: &str) -> bool {
    use objc2_app_kit::{NSPasteboard, NSPasteboardContentsOptions, NSPasteboardTypeString};
    use objc2_foundation::NSString;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let value = zeroize::Zeroizing::new(text.to_owned());
    if app
        .run_on_main_thread(move || {
            let board = NSPasteboard::generalPasteboard();
            board.prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
            // Mark the item for clipboard managers that honor concealed content.
            let _ = board.setString_forType(
                &NSString::new(),
                &NSString::from_str("org.nspasteboard.ConcealedType"),
            );
            let ok = board.setString_forType(&NSString::from_str(&value), unsafe {
                NSPasteboardTypeString
            });
            let _ = tx.send(ok);
        })
        .is_err()
    {
        return false;
    }
    rx.await.unwrap_or(false)
}
