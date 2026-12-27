//! User-initiated live check. Only the ordinary launcher writes the probes.
//! No directory notifications, game settings or save profiles participate.
use super::{Observer, etw::Changes, save_sets, service};
use serde::Serialize;
use std::{fs, io, io::Write, os::windows::fs::OpenOptionsExt, path::Path};
use tauri::{AppHandle, Manager};
use windows_sys::Win32::{
    Foundation::{ERROR_BUSY, ERROR_CANCELLED},
    Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE,
    System::Threading::GetCurrentProcess,
};
use winreg::{RegKey, enums::*};

#[derive(Serialize)]
pub(crate) struct Report {
    mode: &'static str,
    file: bool,
    registry: bool,
    incomplete: bool,
}

impl Report {
    fn unavailable(mode: &'static str) -> Self {
        Self {
            mode,
            file: false,
            registry: false,
            incomplete: true,
        }
    }

    fn observed(mode: &'static str, id: &str, changes: Changes) -> Self {
        let file = format!("\\{id}.sav");
        let registry = format!("\\software\\{id}\\title");
        Self {
            mode,
            file: changes
                .files
                .iter()
                .any(|path| path.to_ascii_lowercase().ends_with(&file)),
            registry: changes
                .keys
                .iter()
                .any(|key| key.to_ascii_lowercase().ends_with(&registry)),
            incomplete: changes.incomplete,
        }
    }
}

pub(super) fn write_probe(dir: &Path, id: &str) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(dir.join(format!("{id}.sav")))?;
    file.write_all(b"Hitode")?;
    drop(file);
    // The launcher's predefined HKCU may have been cached before ETW started.
    // Open the root afresh, as a newly launched game would.
    let mut root = std::ptr::null_mut();
    // SAFETY: RegOpenCurrentUser returns a new handle and does not retain the pointer.
    let status =
        unsafe { windows_sys::Win32::System::Registry::RegOpenCurrentUser(KEY_WRITE, &mut root) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let user = RegKey::predef(root);
    let software = user.open_subkey_with_flags("Software", KEY_WRITE)?;
    let (parent, disposition) =
        software.create_subkey_with_options_flags(id, REG_OPTION_VOLATILE, KEY_WRITE)?;
    if disposition != REG_CREATED_NEW_KEY {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let result = parent
        .create_subkey_with_options_flags("Title", REG_OPTION_VOLATILE, KEY_WRITE)
        .and_then(|(key, _)| key.set_value("slot", &1u32));
    let removed = parent.delete_subkey("Title");
    drop(parent);
    let cleaned = software.delete_subkey(id);
    result.and(removed).and(cleaned)
}

fn check(dir: &Path, authorize: bool) -> Report {
    if let Ok(observer) = Observer::prepare() {
        let temporary = matches!(observer, Observer::Temporary(_));
        let report = probe(dir, observer);
        if !authorize || temporary || (report.file && report.registry && !report.incomplete) {
            return report;
        }
    } else if !authorize {
        return Report::unavailable("unavailable");
    }
    super::REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
    match service::authorize() {
        Ok(pipe) => probe(dir, Observer::Temporary(pipe)),
        Err(ERROR_CANCELLED) => Report::unavailable("cancelled"),
        Err(ERROR_BUSY) => Report::unavailable("busy"),
        Err(_) => Report::unavailable("failed"),
    }
}

fn probe(dir: &Path, mut observer: Observer) -> Report {
    let mode = match &observer {
        Observer::Direct(_) => "direct",
        Observer::Installed(_) => "installed",
        Observer::Temporary(_) => "session",
    };
    let id = save_sets::new_random_id("hitode_probe");
    // SAFETY: the current process pseudo handle lives through observation.
    if observer
        .attach(std::process::id(), unsafe { GetCurrentProcess() })
        .is_none()
        || write_probe(dir, &id).is_err()
    {
        return Report::unavailable("failed");
    }
    match observer.finish() {
        Some(changes) => Report::observed(mode, &id, changes),
        None => Report::unavailable("failed"),
    }
}

#[tauri::command]
pub(crate) async fn windows_check_observer(app: AppHandle, authorize: bool) -> Report {
    let Ok(lease) = app.state::<crate::game_storage::Activity>().acquire() else {
        return Report::unavailable("busy");
    };
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        let Ok(data) = app.path().app_data_dir() else {
            return Report::unavailable("failed");
        };
        check(&data, authorize)
    })
    .await
    .unwrap_or_else(|_| Report::unavailable("failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SAVE-17
    #[test]
    fn ordinary_check_never_prompts_or_reports_success_without_receipts() {
        let dir = std::env::current_dir().unwrap();
        let result = check(&dir, false);
        assert!(matches!(
            result.mode,
            "direct" | "installed" | "failed" | "unavailable"
        ));
        if matches!(result.mode, "failed" | "unavailable") {
            assert!(!result.file && !result.registry && result.incomplete);
        }
    }

    // spec: HOST-SAVE-16, HOST-SAVE-17
    #[test]
    fn disposable_probe_is_cleaned_and_unrelated_events_cannot_pass() {
        let id = save_sets::new_random_id("hitode_probe");
        let folder = std::env::temp_dir();
        write_probe(&folder, &id).unwrap();
        assert!(!folder.join(format!("{id}.sav")).exists());
        assert!(
            RegKey::predef(HKEY_CURRENT_USER)
                .open_subkey(format!("Software\\{id}"))
                .is_err()
        );
        let mut changes = Changes::default();
        changes.files.insert(format!("x\\other{id}.sav"));
        changes.keys.insert(format!("x\\Software\\{id}\\Title"));
        let report = Report::observed("session", &id, changes);
        assert!(!report.file && report.registry);
        let mut lost = Changes {
            incomplete: true,
            ..Default::default()
        };
        lost.files.insert(format!("x\\{id}.sav"));
        lost.keys.insert(format!("x\\SOFTWARE\\{id}\\TITLE"));
        let report = Report::observed("installed", &id, lost);
        assert!(report.file && report.registry && report.incomplete);
    }
}
