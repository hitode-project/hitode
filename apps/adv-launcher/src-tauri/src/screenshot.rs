//! Screenshots of the game as it drew it, without the overlay or the touch
//! controls. The shell writes the frame as a PNG; macOS keeps it in
//! Pictures/Hitode, iOS adds it to Photos and Android to the gallery's
//! Pictures/Hitode album.

use chrono::{DateTime, Local};

/// The file name of a screenshot of `title` taken at `at`, safe on every
/// file system: `Title 2026-12-14 11.36.05.png`.
pub(crate) fn file_name(title: &str, at: DateTime<Local>) -> String {
    let title: String = title
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(60)
        .collect();
    let title = title.trim().trim_start_matches('.');
    let title = if title.is_empty() { "Hitode" } else { title };
    format!("{title} {}.png", at.format("%Y-%m-%d %H.%M.%S"))
}

/// Waits off the UI thread for the shell to write the frame
/// ([`adv_shell::Session::screenshot`]).
#[cfg(mobile)]
pub(crate) async fn capture(
    pending: std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pending.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(target_os = "ios")]
mod photos {
    use std::ffi::c_void;
    use std::sync::mpsc::SyncSender;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
    use objc2::{AnyThread, define_class, msg_send, sel};
    use objc2_foundation::{NSError, NSString};
    use objc2_ui_kit::UIImage;

    type Reply = SyncSender<Result<(), String>>;

    define_class!(
        // UIImageWriteToSavedPhotosAlbum reports to a target-action pair; the
        // context carries the reply.
        #[unsafe(super = NSObject)]
        struct PhotosReply;
        unsafe impl NSObjectProtocol for PhotosReply {}
        impl PhotosReply {
            #[unsafe(method(image:didFinishSavingWithError:contextInfo:))]
            fn finished(&self, _image: &UIImage, error: Option<&NSError>, context: *mut c_void) {
                // SAFETY: `save` leaked exactly this box for this call.
                let reply = unsafe { Box::from_raw(context.cast::<Reply>()) };
                let _ = reply.send(match error {
                    Some(error) => Err(error.localizedDescription().to_string()),
                    None => Ok(()),
                });
            }
        }
    );

    thread_local! {
        static TARGET: Retained<PhotosReply> =
            unsafe { msg_send![PhotosReply::alloc(), init] };
    }

    /// Adds the PNG at `path` to Photos; `reply` gets the outcome. The first
    /// call asks for permission to add photos.
    pub(crate) fn save(path: &std::path::Path, reply: Reply) {
        let image = UIImage::imageWithContentsOfFile(&NSString::from_str(&path.to_string_lossy()));
        let Some(image) = image else {
            let _ = reply.send(Err("the screenshot could not be read".into()));
            return;
        };
        let context = Box::into_raw(Box::new(reply)).cast::<c_void>();
        TARGET.with(|target| unsafe {
            let target: &AnyObject = target;
            image.write_to_saved_photos_album(
                Some(target),
                Some(sel!(image:didFinishSavingWithError:contextInfo:)),
                context,
            );
        });
    }
}
#[cfg(target_os = "ios")]
pub(crate) use photos::save as save_to_photos;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_screenshot_name_is_safe_and_dated() {
        let at = Local.with_ymd_and_hms(2026, 12, 14, 11, 36, 5).unwrap();
        assert_eq!(
            file_name("Fate/stay night", at),
            "Fate_stay night 2026-12-14 11.36.05.png"
        );
        assert_eq!(file_name(" .. ", at), "Hitode 2026-12-14 11.36.05.png");
        assert_eq!(file_name(&"長".repeat(80), at).chars().count(), 60 + 24);
    }
}
