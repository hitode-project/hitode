//! Windows-specific checks around the shared save-set and sync transaction engines.

use super::*;
use crate::save_sync;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

#[cfg(test)]
mod tests;

/// An untouched set can acquire an internal empty head when switching away.
/// Keep its revision and causal history, but require the same confirmation as
/// for a new set. A missing or corrupt revision must never count as empty.
pub(super) fn empty_head(rev: &SaveRevision) -> bool {
    rev.kind == RevisionKind::ActiveHead
        && !rev.pinned
        && rev.total_bytes == 0
        && revision_file_count(rev) == 0
        && rev.registry_groups.is_empty()
        && rev.content_digest == compute_content_digest(&rev.groups, &rev.registry_groups)
}

pub(super) fn visible_head(meta: &SaveSetMeta, revisions: &[SaveRevision]) -> Option<String> {
    let id = meta.head_rev.as_ref()?;
    if revisions
        .iter()
        .any(|r| r.rev_id == *id && r.set_id == meta.set_id && empty_head(r))
    {
        return None;
    }
    Some(id.clone())
}

/// External launches use the already materialized set and inherit its
/// one-shot return target without performing any pre-launch disk swap.
pub(crate) fn native_revert_target(app: &AppHandle, game_id: &str) -> Option<String> {
    let data = app.path().app_data_dir().ok()?;
    let index = read_existing_game_sets(&data, game_id)?;
    index
        .temporary_revert_to
        .filter(|id| id != &index.active_set_id && index.set_ids.contains(id))
}

pub(super) fn revert_failed(app: &AppHandle, game_id: &str) {
    use crate::game_windows::tray;
    use tauri::Emitter;
    let message = [
        "未能自动还原存档。请在存档页检查当前进度，再选择「立即还原」。",
        "セーブデータを自動で戻せませんでした。セーブ画面で進行状況を確認してから手動で戻してください。",
        "Could not switch back automatically. Check your progress in Saved data before restoring the previous set.",
    ];
    let _ = app.emit("backup_failed", tray::localized(app, message));
    tray::notify(app, tray::SyncTarget::game(game_id), message);
}

pub(super) fn available_space(path: &Path) -> Reply<u64> {
    let absolute = std::path::absolute(path).map_err(|e| e.to_string())?;
    let dir = absolute
        .ancestors()
        .find(|p| p.is_dir())
        .ok_or("Save volume unavailable")?;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: wide is NUL-terminated, the output is live and the other outputs are optional.
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(format!("Check save volume: {}", io::Error::last_os_error()));
    }
    Ok(available)
}

/// Known folders may each be redirected to a different volume. Check their
/// actual destinations, in addition to the staging volume.
pub(super) fn preflight(roots: &HostRoots<'_>, rev: &SaveRevision) -> Reply<()> {
    let mut volumes = BTreeMap::<_, (PathBuf, u64)>::new();
    for group in &rev.groups {
        let path = windows::resolve(group.hint.anchor, &group.hint.path, roots.game_folder)
            .ok_or("Invalid save destination")?;
        let volume = path
            .components()
            .next()
            .ok_or("Save volume unavailable")?
            .as_os_str()
            .to_owned();
        let (_, bytes) = volumes.entry(volume).or_insert((path, 0));
        for file in &group.files {
            *bytes = bytes.saturating_add(file.size);
        }
    }
    for (path, bytes) in volumes.values() {
        check_disk_space(path, *bytes)?;
    }
    Ok(())
}

/// The launcher lease excludes other Hitode operations. Explorer and other
/// launchers can still start the game while this transaction is staging.
pub(super) fn require_idle(roots: &HostRoots<'_>) -> Reply<()> {
    if windows::native(roots.drive_c)
        && crate::game_windows::exe_running(&roots.game_folder.join(roots.exe))
            .map_err(|e| format!("Check running game: {e}"))?
    {
        return Err("Close the running game before changing its saves.".into());
    }
    Ok(())
}

/// The native process uses the system locale. Editing only the archive code page
/// does not change that process, but swapping its executable needs a decision.
pub(super) fn compatible(meta: &SaveSetMeta, current: &LaunchFingerprint) -> bool {
    meta.compat
        .as_ref()
        .is_none_or(|old| old.exe_sha256 == current.exe_sha256)
}

/// Runs before the sync engine probes for an initial save, including sessions
/// launched externally which did not pass through prepare_launch_save_set.
pub(crate) fn check_native_head(meta: &mut SaveSetMeta, roots: &HostRoots<'_>) -> Reply<()> {
    let fp = compute_launch_fingerprint(&roots.game_folder.join(roots.exe), roots.codepage)
        .map_err(|e| format!("fingerprint executable: {e}"))?;
    if !compatible(meta, &fp) {
        return Err("save_variant_mismatch".into());
    }
    let mut local = windows::Permissions::read(roots.data_dir, &meta.game_id)?;
    for loc in meta.profile.locations.iter().filter(|l| l.enabled) {
        local.require(
            roots.data_dir,
            &meta.game_id,
            loc.anchor,
            &loc.path,
            loc.kind,
        )?;
    }
    // The ordinary head writer persists the binding together with the first save.
    meta.compat.get_or_insert(fp);
    Ok(())
}

/// Make a visible, unpinned safety backup of the same bytes as the sync head.
/// Read files and registry values once, then share their CAS references.
fn backup_core(game: &LibraryGame, roots: &HostRoots<'_>, reg_io: &dyn RegistryIo) -> Reply<()> {
    let data = roots.data_dir;
    if load_pending_tx(data, &game.id).is_some() {
        return Err("save_tx_pending".into());
    }
    let identity = save_sync::load_or_create_device_identity(data).map_err(|e| e.to_string())?;
    let state = save_sync::load_sync_state(data)?;
    let work_key = save_sync::resolve_work_key(game, &state, &identity.device_id, None);
    let index = ensure_game_sets(data, &game.id, work_key).map_err(|e| e.to_string())?;
    if index.temporary_revert_to.is_some() {
        return Ok(());
    }
    let meta = load_set_meta(data, &index.active_set_id).ok_or("active save set missing")?;
    if !has_tracked_targets(&meta.profile) {
        return Ok(());
    }
    save_sync::refresh_active_local_head(game, &index, roots, reg_io, &identity)?;
    let Some(mut head) = load_set_meta(data, &meta.set_id)
        .and_then(|m| m.head_rev)
        .and_then(|id| load_revision(data, &meta.set_id, &id))
    else {
        return Ok(());
    };
    if (revision_file_count(&head) != 0 || !head.registry_groups.is_empty())
        && matching_backup(
            data,
            &head.set_id,
            &head.content_digest,
            &head.groups,
            &head.registry_groups,
        )
        .is_none()
    {
        head.rev_id = new_random_id("rev");
        head.kind = RevisionKind::PreSync;
        head.label = Some("Automatic backup".into());
        head.pinned = false;
        head.created_at = library::now();
        save_revision(data, &head).map_err(|e| format!("save automatic backup: {e}"))?;
    }
    prune_game_revisions(data, &game.id);
    Ok(())
}

/// The session owner holds the gameplay lease until this returns.
pub(crate) fn backup_after_run(app: &AppHandle, game_id: &str) -> Reply<()> {
    let game = lookup_game(app, game_id)?;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(app);
    let roots = build_roots(&data, &drive_c, &game);
    let _guard = saves::lock_profiles();
    with_registry_io(app, &data, &game, |reg| backup_core(&game, &roots, reg))
}
