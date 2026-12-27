//! Launcher file selection and native font discovery.
use std::path::{Path, PathBuf};
#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;

/// File access is restricted to a player-selected file. Transfers contain
/// only the editable tables, never a provider configuration or dialogue.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct Glossary {
    terms: String,
    names: String,
}

fn read_glossary(path: &Path) -> Result<Glossary, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    serde_json::from_reader(std::io::BufReader::new(file)).map_err(|e| e.to_string())
}

/// Player-initiated file handoff. Adapters never receive paths, credentials or dialogue.
#[cfg(windows)]
#[tauri::command]
pub async fn export_vocabulary(
    app: tauri::AppHandle,
    text: String,
    anki: bool,
) -> Result<bool, String> {
    let (extension, name) = if anki {
        ("txt", "anki.txt")
    } else {
        ("json", "vocabulary.json")
    };
    let picker = app
        .dialog()
        .file()
        .add_filter("Vocabulary", &[extension])
        .set_file_name(name);
    tauri::async_runtime::spawn_blocking(move || {
        let Some(file) = picker.blocking_save_file() else {
            return Ok(false);
        };
        let path = file.into_path().map_err(|e| e.to_string())?;
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            return Err("Unexpected file extension".into());
        }
        std::fs::write(path, text).map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn glossary_file(
    app: tauri::AppHandle,
    export: Option<Glossary>,
) -> Result<Option<Glossary>, String> {
    const NAME: &str = "glossary.json";
    #[cfg(desktop)]
    {
        let picker = app.dialog().file().add_filter("JSON", &["json"]);
        tauri::async_runtime::spawn_blocking(move || {
            if let Some(tables) = export {
                if let Some(file) = picker.set_file_name(NAME).blocking_save_file() {
                    let path = file.into_path().map_err(|e| e.to_string())?;
                    std::fs::write(path, serde_json::to_vec_pretty(&tables).unwrap())
                        .map_err(|e| e.to_string())?;
                }
                Ok(None)
            } else {
                picker
                    .blocking_pick_file()
                    .map(|file| {
                        let path = file.into_path().map_err(|e| e.to_string())?;
                        read_glossary(&path)
                    })
                    .transpose()
            }
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(mobile)]
    {
        use tauri::Manager;
        use tauri_plugin_storage::StorageExt;
        let dir = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("glossary");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        if let Some(tables) = export {
            let path = dir.join(NAME);
            std::fs::write(&path, serde_json::to_vec_pretty(&tables).unwrap())
                .map_err(|e| e.to_string())?;
            #[cfg(target_os = "ios")]
            app.storage().share_file(&path).await?;
            #[cfg(target_os = "android")]
            {
                let saved = app.storage().save_file(&path, NAME).await;
                let _ = std::fs::remove_file(path);
                saved?;
            }
            return Ok(None);
        }
        let exts = &["json"];
        let Some(path) = app
            .storage()
            .pick_file_filtered(&dir, exts, exts)
            .await?
            .path
        else {
            return Ok(None);
        };
        let result = read_glossary(&path);
        cleanup_rejected_pick(&dir, &path, cfg!(target_os = "ios"));
        result.map(Some)
    }
}

#[tauri::command]
#[cfg(desktop)]
pub async fn pick_game_file(app: tauri::AppHandle, kind: String) -> Result<Option<String>, String> {
    let picker = app.dialog().file();
    let picker = match kind.as_str() {
        #[cfg(windows)]
        "locale_emulator" => picker.add_filter("Locale Emulator (LEProc.exe)", &["exe"]),
        "disc" => picker.add_filter(
            "Disc image",
            &["iso", "cue", "bin", "img", "ccd", "mds", "mdf", "nrg"],
        ),
        "font" => picker.add_filter("Font", &["ttf", "ttc", "otf", "otc"]),
        "sound_bank" => picker.add_filter("SoundFont", &["sf2", "sf3"]),
        "registry" => picker.add_filter("Registry file", &["reg", "bat", "cmd"]),
        "run" => picker.add_filter(
            "Executable, script or registry",
            &["exe", "bat", "cmd", "reg"],
        ),
        "component" => picker.add_filter("Runtime installer or DLL", &["exe", "dll", "cab"]),
        _ => return Err("unknown file type".into()),
    };
    // A font or SoundFont is copied, so moving or deleting the picked file
    // keeps it installed; the copy shows among the imported files to delete.
    let files = if matches!(kind.as_str(), "font" | "sound_bank") {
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
                if kind == "sound_bank" {
                    check_sound_bank(&path)?;
                } else if font_file(path.clone()).families.is_empty() {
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

/// Whether the game's MIDI synthesizer can play the SoundFont at `path`.
#[cfg(not(windows))]
fn check_sound_bank(path: &Path) -> Result<(), String> {
    adv_shell::check_sound_bank(path)
}

#[cfg(windows)]
fn check_sound_bank(_path: &Path) -> Result<(), String> {
    Err("games do not run on this platform".into())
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
        "sound_bank" => (&["sf2", "sf3"], &["sf2", "sf3"]),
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
    let Some(path) = app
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
    if kind == "sound_bank" {
        let bank = path.clone();
        let checked = tauri::async_runtime::spawn_blocking(move || check_sound_bank(&bank))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(error) = checked {
            cleanup_rejected_pick(&files, &path, cfg!(target_os = "ios"));
            return Err(error);
        }
    }
    #[cfg(target_os = "ios")]
    let path = {
        let folder = fresh_folder(&files)?;
        let target = folder.join(path.file_name().ok_or("the file has no name")?);
        std::fs::rename(&path, &target).map_err(|e| e.to_string())?;
        target
    };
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
            #[cfg(windows)]
            {
                let mut fonts = fontdb::Database::new();
                fonts.load_system_fonts();
                let mut names: Vec<_> = fonts
                    .faces()
                    .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
                    .collect();
                names.sort();
                names.dedup();
                return Ok(names);
            }
            #[cfg(not(windows))]
            return Ok(adv_shell::system_font_families());
        };
        Ok(font_file(path).families)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// A font file the settings screen lists: no families if the file is gone
/// or holds no font.
#[derive(serde::Serialize)]
pub struct FontFile {
    path: PathBuf,
    /// Each face's family as Windows falls back to naming it, in English.
    families: Vec<String>,
    /// The faces' other localized family names, which GDI also matches.
    aliases: Vec<String>,
}

fn font_file(path: PathBuf) -> FontFile {
    let mut db = fontdb::Database::new();
    let _ = db.load_font_file(&path);
    let mut families = Vec::new();
    let mut aliases = Vec::new();
    for face in db.faces() {
        // fontdb lists the English name first when the font has one.
        let mut names = face.families.iter().map(|(name, _)| name.clone());
        families.extend(names.next());
        aliases.extend(names);
    }
    families.sort();
    families.dedup();
    aliases.sort();
    aliases.dedup();
    aliases.retain(|name| !families.contains(name));
    FontFile {
        path,
        families,
        aliases,
    }
}

/// An imported font file's families, for the settings screen to keep.
#[tauri::command]
pub async fn read_font_file(path: PathBuf) -> Result<FontFile, String> {
    tauri::async_runtime::spawn_blocking(move || font_file(path))
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(windows))]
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
#[cfg(not(windows))]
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
        let folder = exe.parent().unwrap_or(Path::new(""));
        Ok(GameFonts {
            imported: imported.into_iter().map(font_file).collect(),
            shipped: adv_shell::game_fonts(folder)
                .into_iter()
                .map(|path| FontFile {
                    path: path.strip_prefix(folder).unwrap_or(&path).to_path_buf(),
                    ..font_file(path)
                })
                .collect(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The font files in drive C:'s Fonts folder, by name, which every game
/// installs at its start.
#[cfg(not(windows))]
#[tauri::command]
pub async fn drive_fonts(app: tauri::AppHandle) -> Result<Vec<FontFile>, String> {
    let drive = crate::drive::drive(&app).map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        adv_shell::prefix_fonts(&drive)
            .into_iter()
            .map(|path| FontFile {
                path: path.file_name().map(PathBuf::from).unwrap_or_default(),
                ..font_file(path)
            })
            .collect()
    })
    .await
    .map_err(|e| e.to_string())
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
