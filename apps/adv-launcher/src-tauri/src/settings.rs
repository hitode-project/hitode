//! Launcher file selection and native font discovery.
use std::path::{Path, PathBuf};
#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;

#[tauri::command]
#[cfg(desktop)]
pub async fn pick_game_file(app: tauri::AppHandle, kind: String) -> Result<Option<String>, String> {
    let picker = app.dialog().file();
    let picker = match kind.as_str() {
        "disc" => picker.add_filter(
            "Disc image",
            &["iso", "cue", "bin", "img", "ccd", "mds", "mdf", "nrg"],
        ),
        "font" => picker.add_filter("Font", &["ttf", "ttc", "otf", "otc"]),
        "registry" => picker.add_filter("Registry file", &["reg", "bat", "cmd"]),
        "run" => picker.add_filter(
            "Executable, script or registry",
            &["exe", "bat", "cmd", "reg"],
        ),
        "component" => picker.add_filter("Runtime installer or DLL", &["exe", "dll", "cab"]),
        _ => return Err("unknown file type".into()),
    };
    // A font is copied, so moving or deleting the picked file keeps it
    // installed; the copy shows among the imported files to delete.
    let files = if kind == "font" {
        use tauri::Manager;
        Some(
            app.path()
                .app_data_dir()
                .map_err(|e| e.to_string())?
                .join("files"),
        )
    } else {
        None
    };
    tauri::async_runtime::spawn_blocking(move || {
        let Some(file) = picker.blocking_pick_file() else {
            return Ok(None);
        };
        let path = file.into_path().map_err(|e| e.to_string())?;
        let path = match files {
            Some(files) => {
                if file_families(&path)?.is_empty() {
                    return Err("the file contains no usable font faces".into());
                }
                keep_copy(&files, &path)?
            }
            None => path,
        };
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// A copy of `source` in its own folder under `files`: an earlier copy with
/// the same name and bytes, or a new one.
#[cfg(any(desktop, test))]
fn keep_copy(files: &Path, source: &Path) -> Result<PathBuf, String> {
    let name = source.file_name().ok_or("the file has no name")?;
    let bytes = std::fs::read(source).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(files).map_err(|e| e.to_string())?;
    let mut folders: Vec<_> = std::fs::read_dir(files)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    folders.sort();
    for folder in folders {
        let copy = folder.join(name);
        if std::fs::metadata(&copy).is_ok_and(|meta| meta.len() == bytes.len() as u64)
            && std::fs::read(&copy).is_ok_and(|kept| kept == bytes)
        {
            return Ok(copy);
        }
    }
    let target = fresh_folder(files)?.join(name);
    std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
    Ok(target)
}

/// The system picker shows every file, so the extension is checked here.
/// Direct shared-storage paths on Android can also open descriptors (`.mds`,
/// `.cue`, `.ccd`) beside their data files; single-file copies only accept
/// self-contained images. Copies live beside the library, out of the iOS
/// picker's temporary inbox.
#[tauri::command]
#[cfg(mobile)]
pub async fn pick_game_file(app: tauri::AppHandle, kind: String) -> Result<Option<String>, String> {
    use tauri::Manager;
    use tauri_plugin_storage::StorageExt;
    let (direct_extensions, copy_extensions): (&[&str], &[&str]) = match kind.as_str() {
        "disc" => (
            &["iso", "cue", "bin", "img", "ccd", "mds", "mdf", "nrg"],
            &["iso", "bin", "img", "mdf", "nrg"],
        ),
        "font" => (&["ttf", "ttc", "otf", "otc"], &["ttf", "ttc", "otf", "otc"]),
        "registry" => (&["reg", "bat", "cmd"], &["reg", "bat", "cmd"]),
        "run" => (&["exe", "bat", "cmd", "reg"], &["exe", "bat", "cmd", "reg"]),
        "component" => (&["exe", "dll", "cab"], &["exe", "dll", "cab"]),
        _ => return Err("unknown file type".into()),
    };
    let files = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("files");
    std::fs::create_dir_all(&files).map_err(|e| e.to_string())?;
    #[cfg(target_os = "ios")]
    crate::game_storage::exclude_from_backup(&files);
    let Some(mut path) = app
        .storage()
        .pick_file_filtered(&files, direct_extensions, copy_extensions)
        .await?
        .path
    else {
        return Ok(None);
    };
    let allowed = if cfg!(target_os = "ios") || is_private_copy(&files, &path) {
        copy_extensions
    } else {
        direct_extensions
    };
    let matches = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| allowed.contains(&e.to_ascii_lowercase().as_str()));
    if !matches {
        cleanup_rejected_pick(&files, &path, cfg!(target_os = "ios"));
        return Err(format!("choose a .{} file", allowed.join(" / .")));
    }
    if cfg!(target_os = "ios") {
        let folder = fresh_folder(&files)?;
        let target = folder.join(path.file_name().ok_or("the file has no name")?);
        std::fs::rename(&path, &target).map_err(|e| e.to_string())?;
        path = target;
    }
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[cfg(any(mobile, test))]
fn is_private_copy(files_dir: &std::path::Path, path: &std::path::Path) -> bool {
    files_dir
        .canonicalize()
        .ok()
        .zip(path.canonicalize().ok())
        .is_some_and(|(dir, target)| target.starts_with(dir))
}

/// Removes a private copy created by the mobile picker when validation rejects it,
/// without touching files that live outside `<app_data_dir>/files` on Android.
#[cfg(any(mobile, test))]
pub(crate) fn cleanup_rejected_pick(
    files_dir: &std::path::Path,
    path: &std::path::Path,
    remove_inbox: bool,
) {
    if let Ok(files_dir) = files_dir.canonicalize()
        && let Ok(canonical) = path.canonicalize()
        && let Ok(relative) = canonical.strip_prefix(&files_dir)
    {
        if let Some(std::path::Component::Normal(first)) = relative.components().next() {
            let entry = files_dir.join(first);
            if let Ok(meta) = std::fs::symlink_metadata(&entry) {
                if meta.is_dir() {
                    let _ = std::fs::remove_dir_all(entry);
                } else if meta.is_file() {
                    let _ = std::fs::remove_file(entry);
                }
            }
        }
        return;
    }
    if remove_inbox && std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        let _ = std::fs::remove_file(path);
    }
}

/// A new folder under `parent`, so a kept copy keeps its original name.
#[cfg(any(desktop, target_os = "ios", test))]
fn fresh_folder(parent: &std::path::Path) -> Result<PathBuf, String> {
    for attempt in 0..100u32 {
        let folder = parent.join(format!("file-{}-{attempt}", crate::library::now()));
        match std::fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("cannot create a folder for the file".into())
}

#[tauri::command]
pub async fn font_families(path: Option<PathBuf>) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // The game's renderer discovers installed fonts, including Android's.
        let Some(path) = path else {
            return Ok(adv_shell::system_font_families());
        };
        file_families(&path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The family names of the faces in a font file, sorted.
fn file_families(path: &Path) -> Result<Vec<String>, String> {
    let mut db = fontdb::Database::new();
    db.load_font_file(path).map_err(|e| e.to_string())?;
    let mut names: Vec<_> = db
        .faces()
        .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// A font file the settings screen lists, with its families: none if the
/// file is gone or holds no font.
#[derive(serde::Serialize)]
pub struct FontFile {
    path: PathBuf,
    families: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct GameFonts {
    /// The player's imported files, in the order given.
    imported: Vec<FontFile>,
    /// The files the game ships, which every start installs; paths are
    /// relative to the main program's folder.
    shipped: Vec<FontFile>,
}

/// The game's imported and shipped font files, as the next start installs
/// them.
#[tauri::command]
pub async fn game_fonts(
    app: tauri::AppHandle,
    id: String,
    imported: Vec<PathBuf>,
) -> Result<GameFonts, String> {
    use tauri::Manager;
    let (exe, _, _) = app
        .state::<std::sync::Mutex<crate::library::Library>>()
        .lock()
        .unwrap()
        .launch(&id)
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let families = |path: &Path| file_families(path).unwrap_or_default();
        let folder = exe.parent().unwrap_or(Path::new(""));
        Ok(GameFonts {
            imported: imported
                .into_iter()
                .map(|path| FontFile {
                    families: families(&path),
                    path,
                })
                .collect(),
            shipped: adv_shell::game_fonts(folder)
                .into_iter()
                .map(|path| FontFile {
                    families: families(&path),
                    path: path.strip_prefix(folder).unwrap_or(&path).to_path_buf(),
                })
                .collect(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_pick_cleanup_removes_private_copy_and_keeps_external_files() {
        let base = std::env::temp_dir().join(format!("hitode-pick-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let files = base.join("files");
        let copy_dir = files.join("file-123");
        let copy = copy_dir.join("wrong.txt");
        let external = base.join("external.txt");
        let inbox = base.join("inbox.txt");
        std::fs::create_dir_all(&copy_dir).unwrap();
        std::fs::write(&copy, b"copy").unwrap();
        std::fs::write(&external, b"external").unwrap();
        std::fs::write(&inbox, b"inbox").unwrap();

        cleanup_rejected_pick(&files, &copy, false);
        assert!(!copy_dir.exists());

        assert!(is_private_copy(&files, &files));
        assert!(!is_private_copy(&files, &external));

        cleanup_rejected_pick(&files, &external, false);
        assert!(external.is_file());

        cleanup_rejected_pick(&files, &inbox, true);
        assert!(!inbox.exists());

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn an_imported_font_is_copied_once_per_name_and_content() {
        let base = std::env::temp_dir().join(format!("hitode-font-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let files = base.join("files");
        let picked = base.join("picked");
        std::fs::create_dir_all(&picked).unwrap();
        let source = picked.join("font.ttf");
        std::fs::write(&source, b"first").unwrap();

        let copy = keep_copy(&files, &source).unwrap();
        assert!(copy.starts_with(&files));
        assert_eq!(copy.file_name(), source.file_name());
        std::fs::remove_file(&source).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"first");

        std::fs::write(&source, b"first").unwrap();
        assert_eq!(keep_copy(&files, &source).unwrap(), copy);

        std::fs::write(&source, b"second").unwrap();
        let other = keep_copy(&files, &source).unwrap();
        assert_ne!(other, copy);
        assert_eq!(std::fs::read(&other).unwrap(), b"second");
        assert_eq!(std::fs::read(&copy).unwrap(), b"first");

        std::fs::remove_dir_all(base).unwrap();
    }
}
