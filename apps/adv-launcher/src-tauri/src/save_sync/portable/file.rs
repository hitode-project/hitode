//! Explicit offline transfer. Only portable fields and referenced, verified
//! images enter the archive. No archive filename is used as a local path.
use super::*;
use crate::save_archive::{self, MAX_ZIP_ENTRIES, MAX_ZIP_TOTAL_BYTES, ZipWriteEntry};
use std::io::Read;

const MANIFEST: &str = "hitode-portable.json";
const VERSION: u32 = 1;
const JSON_LIMIT: usize = 2 << 20;
const FILE_LIMIT: u64 = MAX_ZIP_TOTAL_BYTES + (8 << 20);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    version: u32,
    exported_at: u64,
    portable_library: PortableLibrary,
    portable_settings: PortableSettings,
    subtitles: SubtitlePreferences,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PortableFilePreview {
    game_count: usize,
    new_game_count: usize,
    existing_game_count: usize,
    cover_count: usize,
    settings_count: usize,
    has_settings: bool,
    has_subtitles: bool,
    exported_at: u64,
}

struct Archive {
    manifest: Manifest,
    images: BTreeMap<String, Vec<u8>>,
}

impl Manifest {
    fn validate(&self) -> Result<BTreeMap<String, &PortableCoverRef>, String> {
        if self.version != VERSION {
            return Err(format!(
                "Unsupported portable library version {}",
                self.version
            ));
        }
        if !fits(&self.portable_library, LIBRARY_LIMIT)
            || !fits(&self.portable_settings, SETTINGS_LIMIT)
            || !fits(&self.subtitles, 1 << 20)
            || !fits(self, JSON_LIMIT)
        {
            return Err("Portable metadata exceeds size limits".into());
        }
        let mut checked = PortableSettings::default();
        checked.merge(&self.portable_settings);
        if checked != self.portable_settings
            || self
                .subtitles
                .games
                .keys()
                .any(|k| !self.portable_library.contains_key(k))
        {
            return Err("Invalid portable preferences".into());
        }
        let mut images = BTreeMap::new();
        for (key, row) in &self.portable_library {
            let mut clean = row.clone();
            clean.metadata(row.novel(), row.works());
            if !valid_work_key(key)
                || !filename(&row.exe)
                || !portable_title(&row.title)
                || !matches!(row.codepage, 932 | 936 | 950)
                || clean != *row
                || row
                    .exe_fingerprint
                    .as_ref()
                    .is_some_and(|v| !valid_sha256(v))
            {
                return Err("Invalid portable library entry".into());
            }
            if let Some(c) = &row.custom_cover {
                let ext = covers::extension_for_mime(&c.mime).ok_or("Unsupported cover format")?;
                let path = format!("covers/{}.{ext}", c.sha256);
                if !valid_sha256(&c.sha256)
                    || !(1..=COVER_LIMIT).contains(&c.bytes)
                    || images.insert(path, c).is_some_and(|previous| previous != c)
                {
                    return Err("Invalid cover reference".into());
                }
            }
        }
        if images.len() >= MAX_ZIP_ENTRIES
            || images.values().map(|c| c.bytes as u64).sum::<u64>() + JSON_LIMIT as u64
                > MAX_ZIP_TOTAL_BYTES
        {
            return Err("Portable covers exceed the archive limit".into());
        }
        Ok(images)
    }
}

fn export(
    data: &Path,
    games: &[LibraryGame],
    settings: PortableSettingsInput,
    path: &Path,
) -> Result<u64, String> {
    let state = load_sync_state(data)?;
    let own = load_or_create_device_identity(data)
        .map_err(|e| e.to_string())?
        .device_id;
    let (portable_library, _) = snapshot(data, games, true, &state, &own);
    let mut subtitles = SubtitlePreferences::default();
    for g in games {
        if let Some(game) = state.subtitles.portable(&g.id)
            && let Some(key) = resolve_work_key(g, &state, &own, None)
            && portable_library.contains_key(&key)
        {
            subtitles.games.insert(key, game.clone());
        }
    }
    if !subtitles.is_empty() {
        subtitles.global = state.subtitles.global;
    }
    let exported_at = library::now();
    let mut portable_settings = state.portable.settings;
    portable_settings.ingest(settings, exported_at)?;
    let manifest = Manifest {
        version: VERSION,
        exported_at,
        portable_library,
        portable_settings,
        subtitles,
    };
    let images = manifest.validate()?;
    let mut files = vec![ZipWriteEntry {
        path: MANIFEST.into(),
        data: serde_json::to_vec(&manifest).map_err(|e| e.to_string())?,
    }];
    for (path, c) in images {
        files.push(ZipWriteEntry {
            path,
            data: c.verify(data, None)?,
        });
    }
    let bytes = save_archive::write_zip(&files).map_err(|e| e.to_string())?;
    save_sets::check_disk_space(path, bytes.len() as u64)?;
    save_sets::write_atomic_fsync(path, &bytes).map_err(|e| e.to_string())?;
    Ok(bytes.len() as u64)
}

fn read_archive(path: &Path) -> Result<Archive, String> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() <= FILE_LIMIT) {
        return Err("Choose a readable portable library ZIP within the size limit".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(FILE_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > FILE_LIMIT {
        return Err("Portable library ZIP is too large".into());
    }
    let mut files = BTreeMap::new();
    for file in save_archive::list_zip(&bytes, 932, MAX_ZIP_ENTRIES)? {
        if file.size > JSON_LIMIT as u64 || files.insert(file.path.clone(), file).is_some() {
            return Err("Duplicate or oversized archive entry".into());
        }
    }
    let json = files
        .remove(MANIFEST)
        .ok_or("Missing hitode-portable.json")?
        .read(&bytes, JSON_LIMIT)?;
    let value: Value = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
    if value["version"] != VERSION {
        return Err("Unsupported portable library version".into());
    }
    let manifest: Manifest = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    if serde_json::to_value(&manifest).map_err(|e| e.to_string())? != value {
        return Err("Invalid portable library schema".into());
    }
    let mut images = BTreeMap::new();
    for (name, c) in manifest.validate()? {
        let file = files.remove(&name).ok_or("Missing portable cover")?;
        if file.size != c.bytes as u64 {
            return Err("Incorrect cover size".into());
        }
        let image = file.read(&bytes, c.bytes)?;
        covers::validate(&c.mime, &image)?;
        if save_archive::sha256_hex(&image) != c.sha256 {
            return Err("Incorrect cover digest".into());
        }
        images.insert(name, image);
    }
    if !files.is_empty() {
        return Err("Unexpected file in portable library".into());
    }
    Ok(Archive { manifest, images })
}

impl Archive {
    fn preview(&self, data: &Path, games: &[LibraryGame]) -> Result<PortableFilePreview, String> {
        let state = load_sync_state(data)?;
        let own = load_or_create_device_identity(data)
            .map_err(|e| e.to_string())?
            .device_id;
        let keys = game_keys(games, &state, &own);
        let m = &self.manifest;
        let game_count = m.portable_library.len();
        let existing_game_count = m
            .portable_library
            .keys()
            .filter(|k| keys.contains_key(*k))
            .count();
        Ok(PortableFilePreview {
            game_count,
            new_game_count: game_count - existing_game_count,
            existing_game_count,
            cover_count: self.images.len(),
            settings_count: m.portable_settings.record_count(),
            has_settings: !m.portable_settings.is_empty(),
            has_subtitles: !m.subtitles.is_empty(),
            exported_at: m.exported_at,
        })
    }

    fn import(self, data: &Path, lib: &mut library::Library) -> Result<PortableSyncResult, String> {
        let own = load_or_create_device_identity(data)
            .map_err(|e| e.to_string())?
            .device_id;
        let cas = CasStore::new(data);
        for (name, image) in self.images {
            cas.put_blob(&name, &image)?;
        }
        let _guard = lock_sync_state();
        let mut state = load_sync_state_unlocked(data)?;
        (state.portable.library, state.portable.fingerprints) =
            snapshot(data, &lib.games, true, &state, &own);
        let before = state.portable.settings.clone();
        if !state
            .portable
            .settings
            .merge(&self.manifest.portable_settings)
        {
            return Err("Merged preferences exceed 128 KiB".into());
        }
        if before != state.portable.settings {
            state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
        }
        merge_rows(
            data,
            lib.games.clone(),
            state,
            &own,
            self.manifest.portable_library,
            &[],
            Some(&self.manifest.subtitles),
        )?
        .commit(data, lib)
    }
}

#[tauri::command]
pub(crate) async fn save_sync_export_portable_file(
    app: AppHandle,
    settings: PortableSettingsInput,
) -> Result<Option<save_sets::ExportOutcome>, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app
        .state::<Mutex<library::Library>>()
        .lock()
        .unwrap()
        .games
        .clone();
    save_sets::export_interactive(app, "hitode-library.zip".into(), move |path| {
        export(&data, &games, settings, path)
    })
    .await
}

#[tauri::command]
pub(crate) async fn save_sync_pick_portable_file(
    app: AppHandle,
) -> Result<Option<PathBuf>, String> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .add_filter("Hitode", &["zip"])
                .blocking_pick_file()
                .map(|p| p.into_path().map_err(|e| e.to_string()))
                .transpose()
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(mobile)]
    Ok(save_sets::save_pick_import_sources(app, false)
        .await?
        .into_iter()
        .next())
}

#[tauri::command]
pub(crate) async fn save_sync_preview_portable_file(
    app: AppHandle,
    path: PathBuf,
) -> Result<PortableFilePreview, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app
        .state::<Mutex<library::Library>>()
        .lock()
        .unwrap()
        .games
        .clone();
    tauri::async_runtime::spawn_blocking(move || read_archive(&path)?.preview(&data, &games))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn save_sync_import_portable_file(
    app: AppHandle,
    path: PathBuf,
) -> Result<PortableSyncResult, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
        let archive = read_archive(&path)?;
        let result = archive.import(
            &data,
            &mut app.state::<Mutex<library::Library>>().lock().unwrap(),
        )?;
        #[cfg(windows)]
        if result.added_games > 0 || result.updated_games > 0 {
            crate::game_windows::tray::refresh(&app);
        }
        Ok(result)
    })
    .await
    .map_err(|e| e.to_string())?
}

// spec: HOST-SAVE-8 HOST-SAVE-13 HOST-VNDB-5
#[test]
fn portable_file_round_trip_is_private_and_idempotent() {
    use serde_json::json;
    let root = std::env::temp_dir().join(new_random_id("portable"));
    let source = root.join("private-source");
    let dest = root.join("dest");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&dest).unwrap();
    let image = b"\x89PNG\r\n\x1a\nfixture";
    let cover = covers::store(&source, "a", "image/png", image).unwrap();
    let games = ["v1", "v2"].map(|id| LibraryGame {
        id: id.into(),
        title: format!("Title {id}"),
        exe: "remote.exe".into(),
        codepage: 932,
        added_at: 15,
        favorite: true,
        folder: source.clone(),
        program_files: Some(source.clone()),
        custom_cover: Some(cover.clone()),
        vndb: Some(Novel {
            id: id.into(),
            cover: Some("private-art".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    with_sync_state_mut(&source, |s| {
        s.portable.disabled = true;
        s.subtitles.games.insert(
            "v1".into(),
            SharedGame {
                code: "fixture".into(),
                ..Default::default()
            },
        );
    })
    .unwrap();
    fs::write(source.join("windows-saves.json"), "private-rules").unwrap();
    let settings = serde_json::from_value(json!({
        "global":{"theme":"dark","apiKey":"private-key","fetchVndb":true,"fetchBangumi":true,
            "fetchNextmoe":true,"sourcesAsked":true,"vndbAsked":true,"language":"private/path"},
        "games":{"vndb:v1":{"overrides":{"scale":"fit","nativeLaunch":"private-launch"}}}
    }))
    .unwrap();
    let path = root.join("hitode-library.zip");
    export(&source, &games, settings, &path).unwrap();
    let archive = read_archive(&path).unwrap();
    let text = serde_json::to_string(&archive.manifest).unwrap();
    for forbidden in [
        "private",
        "windows-saves",
        "apiKey",
        "fetchVndb",
        "fetchBangumi",
        "fetchNextmoe",
        "sourcesAsked",
        "vndbAsked",
        "programFiles",
        "folder",
    ] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
    let mut lib = library::Library::load(dest.clone()).unwrap();
    lib.games.push(LibraryGame {
        id: "installed".into(),
        title: "Old".into(),
        exe: "local.exe".into(),
        codepage: 932,
        added_at: 1,
        folder: dest.clone(),
        vndb: games[0].vndb.clone(),
        ..Default::default()
    });
    with_sync_state_mut(&dest, |s| s.portable.disabled = true).unwrap();
    let view = archive.preview(&dest, &lib.games).unwrap();
    assert_eq!(
        (
            view.game_count,
            view.new_game_count,
            view.existing_game_count,
            view.cover_count
        ),
        (2, 1, 1, 1)
    );
    assert_eq!(view.settings_count, 2);
    assert!(view.has_settings && view.has_subtitles);
    let result = archive.import(&dest, &mut lib).unwrap();
    assert!(!result.sync_library);
    assert_eq!((result.added_games, result.updated_games), (1, 1));
    assert_eq!(result.subtitles["installed"][0].game.code, "fixture");
    assert_eq!(
        serde_json::to_value(result.portable_settings).unwrap()["global"]["theme"]["value"],
        "dark"
    );
    assert_eq!(lib.games[0].folder, dest);
    assert_eq!(lib.games[0].exe, "local.exe");
    assert_eq!(lib.games[0].title, "Title v1");
    assert!(lib.games[1].folder.as_os_str().is_empty());
    assert_eq!(
        fs::read(covers::directory(&dest).join(lib.games[1].custom_cover.as_ref().unwrap()))
            .unwrap(),
        image
    );
    let mut reloaded = library::Library::load(dest.clone()).unwrap();
    let again = read_archive(&path)
        .unwrap()
        .import(&dest, &mut reloaded)
        .unwrap();
    assert_eq!((again.added_games, again.updated_games), (0, 0));
    assert_eq!(reloaded.games.len(), 2);
    let mut files: Vec<_> = save_archive::read_zip(&fs::read(&path).unwrap(), 932)
        .unwrap()
        .into_iter()
        .map(|f| ZipWriteEntry {
            path: f.path,
            data: f.data,
        })
        .collect();
    let reject = |entries: &[ZipWriteEntry]| {
        fs::write(&path, save_archive::write_zip(entries).unwrap()).unwrap();
        assert!(read_archive(&path).is_err());
    };
    let mut manifest: Value = serde_json::from_slice(&files[0].data).unwrap();
    manifest["version"] = json!(2);
    files[0].data = serde_json::to_vec(&manifest).unwrap();
    reject(&files);
    manifest["version"] = json!(1);
    manifest["portableSettings"]["global"]["apiKey"] = json!({"updatedAt":1,"value":"private"});
    files[0].data = serde_json::to_vec(&manifest).unwrap();
    reject(&files);
    files[0].data = text.into_bytes();
    files[1].data[8] ^= 1;
    reject(&files);
    files[1].data[0] ^= 1;
    reject(&files);
    files[1].data = vec![0; COVER_LIMIT + 1];
    reject(&files);
    fs::remove_dir_all(root).unwrap();
}
