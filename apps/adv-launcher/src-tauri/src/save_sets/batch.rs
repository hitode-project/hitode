//! Batch recovery applies approved packages directly to games with no local saves, and
//! keeps packages for games with existing saves as separate inactive sets
//! unless the player explicitly opts into overwriting with automatic backup.
//! On Windows, overwrite consent never approves a new external path or registry key.
use super::*;
use crate::{library::unlinked::normalized, save_archive::LoadedImportSource, save_sync};

#[derive(Default, Serialize)]
pub(crate) struct BatchImportPreview {
    items: Vec<Preview>,
    failed: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Preview {
    path: PathBuf,
    package_work_key: Option<String>,
    package_game_title: String,
    set_name: String,
    file_count: usize,
    total_bytes: u64,
    matched_game_id: Option<String>,
    confidence: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BatchImportItem {
    path: PathBuf,
    game_id: String,
    set_name: Option<String>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BatchImportOutcome {
    imported: usize,
    applied: usize,
    kept_as_set: usize,
    failed: Vec<String>,
}

fn package(path: &PathBuf, codepage: u32) -> Reply<LoadedImportSource> {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if !(name.ends_with(".htsave") || name.ends_with(".htsave.zip"))
        || !fs::symlink_metadata(path).is_ok_and(|m| {
            m.is_file() && m.len() <= crate::save_archive::MAX_ZIP_TOTAL_BYTES + (8 << 20)
        })
    {
        return Err(
            "Choose a Hitode save package (.htsave or .htsave.zip) within the archive size limit"
                .into(),
        );
    }
    let loaded = load_import_source(std::slice::from_ref(path), codepage)?;
    if loaded.package.is_none() {
        return Err("Missing Hitode save manifest".into());
    }
    Ok(loaded)
}

fn failure(path: &Path, error: String) -> String {
    format!(
        "{}: {error}",
        path.file_name().unwrap_or_default().to_string_lossy()
    )
}

type Matches = BTreeMap<String, Option<String>>;
fn record(index: &mut Matches, key: String, id: &str) {
    if !key.is_empty() {
        index
            .entry(key)
            .and_modify(|v| *v = None)
            .or_insert_with(|| Some(id.into()));
    }
}

fn preview(data: &Path, games: &[LibraryGame], paths: Vec<PathBuf>) -> Reply<BatchImportPreview> {
    let state = save_sync::load_sync_state(data)?;
    let own = save_sync::load_or_create_device_identity(data)
        .map_err(|e| e.to_string())?
        .device_id;
    let mut keys = Matches::new();
    let mut titles = Matches::new();
    for game in games.iter().filter(|g| g.setup.is_none()) {
        if let Some(key) = save_sync::resolve_work_key(game, &state, &own, None) {
            record(&mut keys, key, &game.id);
        }
        record(&mut titles, normalized(&game.title), &game.id);
    }
    let mut result = BatchImportPreview::default();
    for path in paths {
        let loaded = match package(&path, 932) {
            Ok(v) => v,
            Err(e) => {
                result.failed.push(failure(&path, e));
                continue;
            }
        };
        let manifest = loaded.package.unwrap();
        let (matched_game_id, confidence) =
            match manifest.work_key.as_ref().and_then(|key| keys.get(key)) {
                Some(Some(id)) => (Some(id.clone()), "high"),
                _ => match titles.get(&normalized(&manifest.game_title)) {
                    Some(Some(id)) => (Some(id.clone()), "medium"),
                    _ => (None, "unmatched"),
                },
            };
        result.items.push(Preview {
            path,
            package_work_key: manifest.work_key,
            package_game_title: manifest.game_title,
            set_name: manifest.set_name,
            file_count: loaded.files.len(),
            total_bytes: loaded.files.values().map(|b| b.len() as u64).sum(),
            matched_game_id,
            confidence,
        });
    }
    Ok(result)
}

fn approved_destinations(package: &PackageManifest, profile: &SaveProfile) -> bool {
    package.groups.iter().all(|group| {
        group.hint.anchor == Anchor::GameDir
            || profile.locations.iter().any(|loc| {
                loc.enabled
                    && loc.anchor == group.hint.anchor
                    && loc.path.eq_ignore_ascii_case(&group.hint.path)
            })
    }) && package.registry_groups.iter().all(|group| {
        profile
            .registry_keys
            .iter()
            .any(|key| key.enabled && key.path.eq_ignore_ascii_case(&group.hint_key))
    })
}

fn can_apply_live(
    game: &LibraryGame,
    loaded: &LoadedImportSource,
    roots: &HostRoots<'_>,
    overwrite: bool,
) -> bool {
    let meta = load_existing_active_set_meta(roots.data_dir, &game.id);
    let has_head = meta.as_ref().is_some_and(|m| m.head_rev.is_some());
    let profile = meta.map(|m| m.profile).unwrap_or_default();
    if cfg!(windows) && !approved_destinations(loaded.package.as_ref().unwrap(), &profile) {
        return false;
    }
    if overwrite || has_head {
        return overwrite;
    }
    let work_key = crate::metadata::Key::of(game).map(crate::metadata::Key::into_string);
    build_import_plan(
        loaded,
        &PlanContext {
            profile: &profile,
            game_folder: roots.game_folder,
            exe: roots.exe,
            drive_c: roots.drive_c,
            program_files: roots.program_files,
            work_key: work_key.as_deref(),
            codepage: roots.codepage,
            override_target: None,
            override_strip_prefix: None,
        },
    )
    .is_ok_and(|plan| !plan.entries.iter().any(|entry| entry.will_overwrite))
}

fn import_one(
    item: &BatchImportItem,
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg: &dyn RegistryIo,
    overwrite_existing: bool,
    already_applied_game: bool,
) -> Reply<(ImportResult, bool)> {
    let loaded = package(&item.path, game.codepage)?;
    let apply_live =
        !already_applied_game && can_apply_live(game, &loaded, roots, overwrite_existing);
    let name = item
        .set_name
        .as_deref()
        .unwrap_or(&loaded.package.as_ref().unwrap().set_name);
    let request = ExecuteImportRequest {
        paths: vec![item.path.clone()],
        target_set_id: None,
        create_new_set_name: (!apply_live).then(|| name.to_owned()),
        switch_to_new_set: false,
        revert_after_run: false,
        mode: ImportMode::Replace,
        override_anchor: None,
        override_path: None,
        override_kind: None,
        override_strip_prefix: None,
        selected_files: None,
        selected_reg_files: None,
        allow_empty_overwrite: false,
    };
    let result = execute_loaded_import(game, &request, roots, reg, loaded)?;
    Ok((result, apply_live))
}

#[tauri::command]
pub(crate) async fn save_import_batch_pick(app: AppHandle) -> Reply<Vec<PathBuf>> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .add_filter("Hitode", &["htsave", "zip"])
                .blocking_pick_files()
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.into_path().map_err(|e| e.to_string()))
                .collect()
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        let dir = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("save-imports");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        app.storage().pick_packages(&dir).await
    }
}

#[tauri::command]
pub(crate) async fn save_import_batch_preview(
    app: AppHandle,
    paths: Vec<PathBuf>,
) -> Reply<BatchImportPreview> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
    tauri::async_runtime::spawn_blocking(move || preview(&data, &games, paths))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn save_import_batch_execute(
    app: AppHandle,
    items: Vec<BatchImportItem>,
    overwrite_existing: Option<bool>,
) -> Reply<BatchImportOutcome> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive = drive_c_for(&app);
    let overwrite = overwrite_existing.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
        let mut out = BatchImportOutcome::default();
        let mut applied_games = BTreeSet::new();
        for item in items {
            let already_applied = applied_games.contains(&item.game_id);
            let result = lookup_game(&app, &item.game_id).and_then(|game| {
                let _guard = saves::lock_profiles();
                let roots = build_roots(&data, &drive, &game);
                with_registry_io(&app, &data, &game, |reg| {
                    import_one(&item, &game, &roots, reg, overwrite, already_applied)
                })
            });
            match result {
                Ok((_, true)) => {
                    out.imported += 1;
                    out.applied += 1;
                    applied_games.insert(item.game_id);
                }
                Ok((_, false)) => {
                    out.imported += 1;
                    out.kept_as_set += 1;
                }
                Err(e) => out.failed.push(failure(&item.path, e)),
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
fn write_package(path: &Path, key: &str, title: &str, anchor: Anchor, location: &str) {
    let bytes = b"fixture";
    let manifest = PackageManifest {
        version: crate::save_archive::PACKAGE_VERSION,
        set_id: "set".into(),
        set_name: "Backup".into(),
        work_key: Some(key.into()),
        game_title: title.into(),
        created_at: 1,
        registry_groups: vec![],
        groups: vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor,
                path: location.into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "slot.sav".into(),
                size: 7,
                sha256: sha256_hex(bytes),
                mtime_ms: 1,
            }],
        }],
    };
    let files = BTreeMap::from([(("primary".into(), "slot.sav".into()), bytes.to_vec())]);
    fs::write(path, encode_hitode_package(&manifest, &files).unwrap()).unwrap();
}

// spec: HOST-SAVE-7 HOST-SAVE-12 HOST-SAVE-13
#[test]
fn batch_packages_are_independent_and_stay_inactive() {
    let root = std::env::temp_dir().join(new_random_id("batch"));
    let data = root.join("data");
    let folder = root.join("game");
    let drive = root.join("drive");
    fs::create_dir_all(folder.join("savedata")).unwrap();
    fs::create_dir_all(&data).unwrap();
    let game = LibraryGame {
        id: "game".into(),
        title: "Test Title".into(),
        codepage: 932,
        folder: folder.clone(),
        exe: "test.exe".into(),
        ..Default::default()
    };
    save_sync::set_work_key_override(&data, &game.id, Some("manual:1")).unwrap();
    let make = |file: &str, key: &str, title: &str| {
        let path = root.join(file);
        write_package(&path, key, title, Anchor::GameDir, "savedata");
        path
    };
    let a = make("one.htsave.zip", "manual:1", "Other");
    let b = make("two.htsave", "manual:2", "test-title!");
    let c = make("three.htsave.zip", "manual:3", "Unknown");
    let bad = root.join("broken.htsave.zip");
    fs::write(&bad, b"broken").unwrap();
    let result = preview(
        &data,
        std::slice::from_ref(&game),
        vec![a.clone(), bad, b.clone(), c],
    )
    .unwrap();
    assert_eq!(result.failed.len(), 1);
    assert_eq!(
        result
            .items
            .iter()
            .map(|v| v.confidence)
            .collect::<Vec<_>>(),
        ["high", "medium", "unmatched"]
    );
    assert_eq!(result.items[0].total_bytes, 7);
    assert_eq!(result.items[0].file_count, 1);
    let mut other = game.clone();
    other.id = "other".into();
    assert_eq!(
        preview(&data, &[game.clone(), other], vec![b])
            .unwrap()
            .items[0]
            .confidence,
        "unmatched"
    );
    let roots = build_roots(&data, &drive, &game);
    let item = BatchImportItem {
        path: a,
        game_id: game.id.clone(),
        set_name: Some("Restored".into()),
    };
    // 1. Existing live save is preserved as an inactive set by default.
    let live = folder.join("savedata/slot.sav");
    fs::write(&live, b"live").unwrap();
    let (result, applied) =
        import_one(&item, &game, &roots, &NoopRegistryIo, false, false).unwrap();
    assert!(!applied);
    assert!(!result.switched);
    assert_eq!(
        load_set_meta(&data, &result.set_id).unwrap().name,
        "Restored"
    );
    assert_eq!(fs::read(&live).unwrap(), b"live");

    // 2. Explicit overwrite backs up previous live save first and applies in place.
    let (overwritten, applied) =
        import_one(&item, &game, &roots, &NoopRegistryIo, true, false).unwrap();
    assert!(applied);
    assert!(overwritten.backup_rev_id.is_some());
    assert_eq!(fs::read(&live).unwrap(), b"fixture");

    // 3. A second package for the same game in the same batch never clobbers the first.
    let (_, applied_second) =
        import_one(&item, &game, &roots, &NoopRegistryIo, true, true).unwrap();
    assert!(!applied_second);

    // 4. A fresh game with no local saves applies directly live even with overwrite_existing=false.
    let fresh_folder = root.join("fresh_game");
    fs::create_dir_all(fresh_folder.join("savedata")).unwrap();
    let fresh_game = LibraryGame {
        id: "fresh".into(),
        title: "Fresh".into(),
        codepage: 932,
        folder: fresh_folder.clone(),
        exe: "fresh.exe".into(),
        ..Default::default()
    };
    let fresh_roots = build_roots(&data, &drive, &fresh_game);
    let fresh_item = BatchImportItem {
        path: item.path.clone(),
        game_id: fresh_game.id.clone(),
        set_name: Some("FromPhone".into()),
    };
    let (_, applied_fresh) = import_one(
        &fresh_item,
        &fresh_game,
        &fresh_roots,
        &NoopRegistryIo,
        false,
        false,
    )
    .unwrap();
    assert!(applied_fresh);
    assert_eq!(
        fs::read(fresh_folder.join("savedata/slot.sav")).unwrap(),
        b"fixture"
    );

    fs::write(&item.path, b"changed").unwrap();
    assert!(import_one(&item, &game, &roots, &NoopRegistryIo, false, false).is_err());
    fs::remove_dir_all(root).unwrap();
}

// spec: HOST-SAVE-7 HOST-SAVE-13
#[cfg(windows)]
#[test]
fn batch_overwrite_does_not_approve_external_destinations() {
    let root = std::env::temp_dir().join(new_random_id("batch"));
    let data = root.join("data");
    let drive = root.join("drive");
    let location = "AppData/Roaming/Studio/Title";
    let destination = drive.join("users/player").join(location);
    let game = LibraryGame {
        id: "game".into(),
        folder: root.join("game"),
        exe: "game.exe".into(),
        codepage: 932,
        ..Default::default()
    };
    fs::create_dir_all(&destination).unwrap();
    fs::create_dir_all(&game.folder).unwrap();
    let roots = build_roots(&data, &drive, &game);
    let item = BatchImportItem {
        path: root.join("external.htsave"),
        game_id: game.id.clone(),
        set_name: None,
    };
    write_package(
        &item.path,
        "manual:1",
        "Title",
        Anchor::UserProfile,
        location,
    );
    let live = destination.join("slot.sav");
    for overwrite in [false, true] {
        let (result, applied) =
            import_one(&item, &game, &roots, &NoopRegistryIo, overwrite, false).unwrap();
        assert!(!applied && !result.switched && !live.exists());
        let active = load_existing_active_set_meta(&data, &game.id).unwrap();
        assert_ne!(result.set_id, active.set_id);
        assert!(active.profile.locations.is_empty());
    }

    let mut manifest = package(&item.path, 932).unwrap().package.unwrap();
    let (_, mut profile, _) = update_set_profile(&data, &game.id, None, None, None, |p| {
        ensure_groups_in_profile(p, &manifest.groups, 1);
        true
    })
    .unwrap();
    let (_, applied) = import_one(&item, &game, &roots, &NoopRegistryIo, false, false).unwrap();
    assert!(applied);
    assert_eq!(fs::read(live).unwrap(), b"fixture");

    let key = r"HKCU\Software\Studio\Title";
    manifest.registry_groups.push(SnapshotRegistryGroup {
        group_id: "settings".into(),
        hint_key: key.into(),
        tree: Default::default(),
    });
    assert!(!approved_destinations(&manifest, &profile));
    ensure_registry_in_profile(&mut profile, std::iter::once(key), 1);
    assert!(approved_destinations(&manifest, &profile));
    profile.registry_keys[0].enabled = false;
    assert!(!approved_destinations(&manifest, &profile));
    profile.registry_keys[0].enabled = true;
    profile.locations[0].enabled = false;
    assert!(!approved_destinations(&manifest, &profile));
    fs::remove_dir_all(root).unwrap();
}
