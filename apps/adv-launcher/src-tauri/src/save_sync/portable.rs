//! Portable library metadata has no local roots, executable paths or launch options.
//! Background reads stage verified rows. Only the library owner applies them.
pub(crate) mod file;
mod settings;
use super::*;
use crate::{
    covers,
    game_storage::Activity,
    metadata::{Novel, Work},
};
use serde_json::Value;
pub(crate) use settings::{PortableSettings, PortableSettingsInput};
use tauri::{AppHandle, Manager};

const SETTINGS_LIMIT: usize = 128 * 1024;
const LIBRARY_LIMIT: usize = 512 * 1024;
const COVER_LIMIT: usize = 2 * 1024 * 1024;
const HEAD_LIMIT: usize = 4 * 1024 * 1024 - 4096;

fn fits(value: &impl Serialize, limit: usize) -> bool {
    serde_json::to_vec(value).is_ok_and(|v| v.len() <= limit)
}

pub(crate) type PortableLibrary = BTreeMap<String, Entry>;
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Entry {
    title: String,
    title_updated_at: u64,
    favorite: bool,
    favorite_updated_at: u64,
    nsfw: bool,
    nsfw_updated_at: u64,
    order: usize,
    added_at: u64,
    updated_at: u64,
    exe: String,
    codepage: u32,
    vndb: Option<Value>,
    works: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_cover: Option<PortableCoverRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exe_fingerprint: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PortableCoverRef {
    sha256: String,
    mime: String,
    bytes: usize,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Mirror {
    pub(super) disabled: bool,
    library: PortableLibrary,
    settings: PortableSettings,
    pending: PortableLibrary,
    pub(super) fingerprints: BTreeMap<String, String>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PortableSyncResult {
    sync_library: bool,
    portable_settings: PortableSettings,
    added_games: usize,
    updated_games: usize,
    older_peers: Vec<String>,
    reachable_sources: usize,
    subtitles: BTreeMap<String, Vec<SharedSubtitles>>,
    work_keys: BTreeMap<String, String>,
    errors: Vec<String>,
}

fn local_cover(data: &Path, name: &str) -> Option<PortableCoverRef> {
    let mime = covers::content_type(name)?;
    let path = covers::directory(data).join(name);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > COVER_LIMIT as u64 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    covers::validate(mime, &bytes).ok()?;
    let (sha256, _) = CasStore::new(data).put_blob(name, &bytes).ok()?;
    Some(PortableCoverRef {
        sha256,
        mime: mime.into(),
        bytes: bytes.len(),
    })
}

impl PortableCoverRef {
    fn verify(&self, data: &Path, source: Option<&dyn SyncTransport>) -> Result<Vec<u8>, String> {
        if !(1..=COVER_LIMIT).contains(&self.bytes) || !valid_sha256(&self.sha256) {
            return Err("Invalid cover".into());
        }
        let cas = CasStore::new(data);
        let raw = cas.get_raw_blob(&self.sha256).or_else(|_| {
            source
                .filter(|t| t.protected())
                .ok_or("Missing cover")?
                .get_blob(&self.sha256)
        })?;
        if raw.len() > COVER_LIMIT + 1 {
            return Err("Oversized cover".into());
        }
        let bytes = CasStore::verify_bounded_blob(&self.sha256, &raw, self.bytes)?;
        if bytes.len() != self.bytes {
            return Err("Incorrect cover size".into());
        }
        covers::validate(&self.mime, &bytes)?;
        cas.put_raw_blob(&self.sha256, &raw)?;
        Ok(bytes)
    }
}

pub(crate) fn portable_title(title: &str) -> bool {
    !title.trim().is_empty()
        && title.len() <= 1024
        && !title.contains('\\')
        && !title.starts_with(['/', '~'])
        && !title.contains(":/")
        && !title.chars().any(char::is_control)
}

pub(crate) fn filename(exe: &str) -> bool {
    exe.len() <= 255
        && !exe.contains(['/', char::from(92), ':'])
        && !exe.chars().any(char::is_control)
        && exe.to_ascii_lowercase().ends_with(".exe")
}

impl Entry {
    pub(crate) fn display_title(&self) -> Option<&str> {
        portable_title(&self.title).then_some(self.title.trim())
    }

    fn metadata(&mut self, mut novel: Option<Novel>, mut works: Vec<Work>) {
        if let Some(v) = &mut novel {
            v.cover = None
        }
        self.vndb = novel.and_then(|v| serde_json::to_value(v).ok());
        self.works = works
            .iter_mut()
            .filter_map(|w| {
                w.cover = None;
                w.banner = None;
                serde_json::to_value(w).ok()
            })
            .collect();
    }
    fn novel(&self) -> Option<Novel> {
        self.vndb
            .clone()
            .and_then(|v| serde_json::from_value::<Novel>(v).ok())
            .filter(|v| {
                v.id.strip_prefix('v')
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            })
    }
    fn works(&self) -> Vec<Work> {
        self.works
            .iter()
            .filter_map(|v| serde_json::from_value::<Work>(v.clone()).ok())
            .filter(|w| valid_work_key(&w.id))
            .collect()
    }
    fn merge(&mut self, next: &Self) {
        let mut row = if next.updated_at > self.updated_at {
            next.clone()
        } else {
            self.clone()
        };
        let title = if (next.title_updated_at, &next.title) > (self.title_updated_at, &self.title) {
            next
        } else {
            &*self
        };
        row.title.clone_from(&title.title);
        row.title_updated_at = title.title_updated_at;
        (row.favorite_updated_at, row.favorite) = (self.favorite_updated_at, self.favorite)
            .max((next.favorite_updated_at, next.favorite));
        (row.nsfw_updated_at, row.nsfw) =
            (self.nsfw_updated_at, self.nsfw).max((next.nsfw_updated_at, next.nsfw));
        *self = row;
    }
}

pub(crate) fn enabled(state: &SyncLocalState) -> bool {
    !state.portable.disabled
}

pub(crate) fn fingerprint(state: &SyncLocalState, key: &str) -> Option<String> {
    state.portable.library.get(key)?.exe_fingerprint.clone()
}

pub(super) fn capture(data: &Path, games: &[LibraryGame], full: bool) -> Result<(), String> {
    let own = load_or_create_device_identity(data)
        .map_err(|e| e.to_string())?
        .device_id;
    let state = load_sync_state(data)?;
    if state.portable.disabled {
        return Ok(());
    }
    let (mut rows, fingerprints) = snapshot(data, games, full, &state, &own);
    let _guard = lock_sync_state();
    let mut current = load_sync_state_unlocked(data)?;
    if current.portable.disabled || current.portable.library != state.portable.library {
        return Ok(());
    }
    if !full {
        for (key, row) in state.portable.library {
            rows.entry(key).or_insert(row);
        }
    }
    let rows = bounded(rows);
    if rows != current.portable.library || fingerprints != current.portable.fingerprints {
        current.portable.fingerprints = fingerprints;
        current.portable.library = rows;
        current.local_head_seq = current.local_head_seq.max(1).saturating_add(1);
        save_sync_state_unlocked(data, &current).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn snapshot(
    data: &Path,
    games: &[LibraryGame],
    full: bool,
    state: &SyncLocalState,
    own: &str,
) -> (PortableLibrary, BTreeMap<String, String>) {
    let mut rows = PortableLibrary::new();
    let mut fingerprints = if full {
        BTreeMap::new()
    } else {
        state.portable.fingerprints.clone()
    };
    for (order, g) in games.iter().enumerate() {
        if g.setup.is_some() || !filename(&g.exe) || !portable_title(&g.title) {
            continue;
        }
        let Some(key) = resolve_work_key(g, state, own, None) else {
            continue;
        };
        let old = state.portable.library.get(&key);
        let start = g.added_at.max(1);
        let now = library::now();
        let stamp = |same: bool, time: u64| {
            if same {
                time
            } else {
                now.max(time.saturating_add(1))
            }
        };
        let mut row = Entry {
            title: g.title.clone(),
            favorite: g.favorite,
            nsfw: g.nsfw,
            exe: g.exe.clone(),
            codepage: g.codepage,
            title_updated_at: old.map_or(start, |o| stamp(o.title == g.title, o.title_updated_at)),
            favorite_updated_at: old.map_or(start, |o| {
                stamp(o.favorite == g.favorite, o.favorite_updated_at)
            }),
            nsfw_updated_at: old.map_or(start, |o| stamp(o.nsfw == g.nsfw, o.nsfw_updated_at)),
            updated_at: old.map_or(start, |o| o.updated_at),
            added_at: g.added_at,
            order: if full {
                order
            } else {
                old.map_or(order, |o| o.order)
            },
            custom_cover: g.custom_cover.as_deref().and_then(|n| local_cover(data, n)),
            exe_fingerprint: if g.folder.as_os_str().is_empty() {
                old.and_then(|o| o.exe_fingerprint.clone())
            } else {
                compute_launch_fingerprint(&g.folder.join(&g.exe), g.codepage)
                    .ok()
                    .map(|f| f.exe_sha256)
                    .or_else(|| old.and_then(|o| o.exe_fingerprint.clone()))
            },
            ..Default::default()
        };
        row.metadata(g.vndb.clone(), g.works.clone());
        if old.is_some_and(|o| o != &row) {
            row.updated_at = stamp(false, row.updated_at)
        }
        if let Some(hash) = &row.exe_fingerprint {
            fingerprints.insert(g.id.clone(), hash.clone());
        }
        rows.entry(key).or_insert(row);
    }
    (rows, fingerprints)
}

fn bounded(rows: PortableLibrary) -> PortableLibrary {
    let mut left = LIBRARY_LIMIT - 2;
    rows.into_iter()
        .filter(|(k, v)| {
            let size = serde_json::to_vec(v).map_or(usize::MAX, |b| b.len() + k.len() + 4);
            if size > left {
                return false;
            }
            left -= size;
            true
        })
        .collect()
}

pub(crate) fn validate(doc: &DeviceHeadsDoc) -> Result<(), String> {
    if !fits(&doc.portable_library, LIBRARY_LIMIT)
        || !fits(&doc.portable_settings, SETTINGS_LIMIT)
        || !fits(doc, 4 * 1024 * 1024)
    {
        return Err("Oversized device metadata".into());
    }
    Ok(())
}
pub(super) fn project(doc: &mut DeviceHeadsDoc, state: &SyncLocalState, protected: bool) -> bool {
    let old = std::mem::take(&mut doc.portable_library);
    let settings = std::mem::take(&mut doc.portable_settings);
    if protected && !state.portable.disabled {
        doc.portable_library.clone_from(&state.portable.library);
        doc.portable_settings.clone_from(&state.portable.settings);
        if !fits(doc, HEAD_LIMIT) {
            doc.portable_library.clear();
        }
        if !fits(doc, HEAD_LIMIT) {
            doc.portable_settings = Default::default();
        }
    }
    old != doc.portable_library || settings != doc.portable_settings
}
pub(super) fn upload(
    data: &Path,
    t: &dyn SyncTransport,
    doc: &DeviceHeadsDoc,
) -> Result<(), String> {
    if !t.protected() || t.is_local_only() {
        return Ok(());
    }
    let keys: Vec<_> = doc
        .portable_library
        .values()
        .filter_map(|r| r.custom_cover.as_ref().map(|c| c.sha256.clone()))
        .collect();
    if keys.is_empty() {
        return Ok(());
    }
    let found = t.existing_blobs(&keys)?;
    for key in keys {
        if !found.contains(&key) {
            t.put_blob(&key, &CasStore::new(data).get_raw_blob(&key)?)?
        }
    }
    Ok(())
}
pub(super) fn reachable(data: &Path, out: &mut BTreeSet<String>) {
    if let Ok(state) = load_sync_state(data) {
        for row in state
            .portable
            .library
            .values()
            .chain(state.portable.pending.values())
        {
            if let Some(c) = &row.custom_cover {
                out.insert(c.sha256.clone());
            }
        }
    }
}

pub(crate) struct Downloaded {
    rows: PortableLibrary,
    settings: PortableSettings,
}

pub(crate) fn stage(
    data: &Path,
    t: &dyn SyncTransport,
    doc: &DeviceHeadsDoc,
) -> Result<(), String> {
    if let Some(downloaded) = download(data, t, doc)? {
        downloaded.store(data)?;
    }
    Ok(())
}

pub(crate) fn download(
    data: &Path,
    t: &dyn SyncTransport,
    doc: &DeviceHeadsDoc,
) -> Result<Option<Downloaded>, String> {
    download_with(data, t, doc, |_| true)
}

pub(crate) fn download_with(
    data: &Path,
    t: &dyn SyncTransport,
    doc: &DeviceHeadsDoc,
    mut reserve: impl FnMut(usize) -> bool,
) -> Result<Option<Downloaded>, String> {
    if !t.protected() || (doc.portable_library.is_empty() && doc.portable_settings.is_empty()) {
        return Ok(None);
    }
    validate(doc)?;
    if load_sync_state(data)?.portable.disabled {
        return Ok(None);
    }
    let mut rows = PortableLibrary::new();
    for (key, incoming) in &doc.portable_library {
        if !valid_work_key(key)
            || !filename(&incoming.exe)
            || !portable_title(&incoming.title)
            || !matches!(incoming.codepage, 932 | 936 | 950)
        {
            continue;
        }
        let mut row = incoming.clone();
        row.metadata(incoming.novel(), incoming.works());
        row.exe_fingerprint = row.exe_fingerprint.filter(|hash| valid_sha256(hash));
        if let Some(c) = &row.custom_cover {
            if !CasStore::new(data).has_valid_blob(&c.sha256) && !reserve(c.bytes.saturating_add(1))
            {
                return Ok(None);
            }
            c.verify(data, Some(t))?;
        }
        rows.insert(key.clone(), row);
    }
    Ok(Some(Downloaded {
        rows,
        settings: doc.portable_settings.clone(),
    }))
}

impl Downloaded {
    pub(crate) fn store(self, data: &Path) -> Result<(), String> {
        let Self { rows, settings } = self;
        with_sync_state_mut(data, |state| {
            if state.portable.disabled {
                return;
            }
            let before = state.portable.settings.clone();
            state.portable.settings.merge(&settings);
            if before != state.portable.settings {
                state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
            }
            let mut pending = std::mem::take(&mut state.portable.pending);
            for (key, row) in rows {
                pending
                    .entry(key)
                    .and_modify(|e| e.merge(&row))
                    .or_insert(row);
            }
            state.portable.pending = bounded(pending);
        })
    }
}

fn attach(g: &mut LibraryGame, row: &Entry, new: bool) {
    let novel = row.novel();
    if new || (g.vndb.is_none() && g.works.is_empty()) {
        g.vndb = novel;
        g.works = row.works();
        return;
    }
    if let Some(v) = novel
        && g.vndb.is_none()
        && crate::metadata::work_keys(g).contains(&format!("vndb:{}", v.id))
    {
        g.vndb = Some(v);
    }
    for w in row.works() {
        if g.works.iter().any(|old| old.source == w.source) {
            continue;
        }
        if let Some(v) = &g.vndb {
            if w.vndb.as_ref() != Some(&v.id) {
                continue;
            }
        } else if !g.works.iter().any(|old| old.joined(&w)) {
            continue;
        }
        g.works.push(w);
    }
}

fn game_keys(games: &[LibraryGame], state: &SyncLocalState, own: &str) -> BTreeMap<String, usize> {
    let mut keys = BTreeMap::new();
    for (i, g) in games.iter().enumerate() {
        if let Some(k) = resolve_work_key(g, state, own, None) {
            keys.entry(k).or_insert(i);
            if !state.work_key_overrides.contains_key(&g.id) {
                for alias in crate::metadata::work_keys(g) {
                    keys.entry(alias).or_insert(i);
                }
            }
        }
    }
    keys
}

pub(super) fn apply(
    data: &Path,
    store: &Mutex<library::Library>,
    activity: &Activity,
    docs: &[DeviceHeadsDoc],
) -> Result<Option<PortableSyncResult>, String> {
    let Ok(lease) = activity.acquire() else {
        // The verified rows remain staged until the next idle pass.
        return Ok(None);
    };
    let games = store.lock().unwrap().games.clone();
    capture(data, &games, true)?;
    apply_snapshot(data, store, games, docs, &lease)
}

fn apply_snapshot(
    data: &Path,
    store: &Mutex<library::Library>,
    games: Vec<LibraryGame>,
    docs: &[DeviceHeadsDoc],
    _lease: &crate::game_storage::Lease,
) -> Result<Option<PortableSyncResult>, String> {
    let own = load_or_create_device_identity(data)
        .map_err(|e| e.to_string())?
        .device_id;
    let _guard = lock_sync_state();
    let mut state = load_sync_state_unlocked(data)?;
    if state.portable.disabled {
        // Manual file exports still need local work keys to project game overrides.
        let work_keys = games
            .iter()
            .filter_map(|g| Some((g.id.clone(), resolve_work_key(g, &state, &own, None)?)))
            .collect();
        return Ok(Some(PortableSyncResult {
            work_keys,
            ..Default::default()
        }));
    }
    let rows = std::mem::take(&mut state.portable.pending);
    let before = if rows.is_empty() {
        None
    } else {
        Some(serde_json::to_vec(&games).map_err(|e| e.to_string())?)
    };
    let merged = merge_rows(data, games, state, &own, rows, docs, None)?;
    // Other callers lock the library before sync state. Never wait in the
    // opposite order. Local metadata edits do not require an activity lease.
    let Ok(mut lib) = store.try_lock() else {
        return Ok(None);
    };
    if let Some(before) = before
        && serde_json::to_vec(&lib.games).map_err(|e| e.to_string())? != before
    {
        return Ok(None);
    }
    merged.commit(data, &mut lib).map(Some)
}

struct Merged {
    games: Vec<LibraryGame>,
    state: SyncLocalState,
    result: PortableSyncResult,
}

// Caller holds the sync state lock. A manual import must neither drain
// pending network transfers nor change the user's automatic sync switch.
fn merge_rows(
    data: &Path,
    mut games: Vec<LibraryGame>,
    mut state: SyncLocalState,
    own: &str,
    rows: PortableLibrary,
    docs: &[DeviceHeadsDoc],
    manual: Option<&SubtitlePreferences>,
) -> Result<Merged, String> {
    let mut result = PortableSyncResult {
        sync_library: !state.portable.disabled,
        ..Default::default()
    };
    let mut keys = game_keys(&games, &state, own);
    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by_key(|(_, row)| row.order);
    for (key, remote) in rows {
        let existing = keys.get(&key).copied();
        let mut row = remote.clone();
        if let Some(local) = state.portable.library.get(&key) {
            row = local.clone();
            row.merge(&remote)
        }
        let new = existing.is_none();
        let index = if let Some(i) = existing {
            i
        } else {
            let mut bytes = [0; 8];
            getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
            let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            games.push(LibraryGame {
                id,
                exe: row.exe.clone(),
                codepage: row.codepage,
                added_at: row.added_at,
                ..Default::default()
            });
            result.added_games += 1;
            games.len() - 1
        };
        let g = &mut games[index];
        let before = serde_json::to_value(&*g).ok();
        g.title.clone_from(&row.title);
        g.favorite = row.favorite;
        g.nsfw = row.nsfw;
        attach(g, &row, new);
        if new && let Some(hash) = &row.exe_fingerprint {
            state
                .portable
                .fingerprints
                .insert(g.id.clone(), hash.clone());
        }
        if new && !crate::metadata::work_keys(g).contains(&key) {
            state.work_key_overrides.insert(g.id.clone(), key.clone());
        }
        if let Some(cp) = state.portable.settings.codepage(&key) {
            g.codepage = cp;
        } else if g.folder.as_os_str().is_empty() {
            g.codepage = row.codepage;
        }
        if row.custom_cover.is_none()
            && state.portable.library.get(&key).is_some_and(|local| {
                local.custom_cover.is_some() && row.updated_at > local.updated_at
            })
        {
            g.custom_cover = None;
        }
        if let Some(cover) = &row.custom_cover {
            let bytes = cover.verify(data, None)?;
            g.custom_cover =
                Some(covers::store(data, &g.id, &cover.mime, &bytes).map_err(|e| e.to_string())?);
        }
        if !new && serde_json::to_value(&*g).ok() != before {
            result.updated_games += 1;
        }
        if !state.work_key_overrides.contains_key(&g.id) {
            for alias in crate::metadata::work_keys(g) {
                keys.entry(alias).or_insert(index);
            }
        }
        keys.insert(key.clone(), index);
        state.portable.library.insert(key, row);
    }
    for g in &games {
        let Some(key) = resolve_work_key(g, &state, own, None) else {
            continue;
        };
        if manual.is_none() {
            history::receive(&mut state, g, &key, docs, own);
        }
        for subtitles in docs.iter().map(|d| &d.subtitles).chain(manual) {
            if let Some(game) = subtitles.games.get(&key) {
                result
                    .subtitles
                    .entry(g.id.clone())
                    .or_default()
                    .push(SharedSubtitles {
                        game: game.clone(),
                        global: subtitles.global.clone(),
                    });
            }
        }
        result.work_keys.insert(g.id.clone(), key);
    }
    state.portable.library = bounded(state.portable.library);
    Ok(Merged {
        games,
        state,
        result,
    })
}

impl Merged {
    fn commit(self, data: &Path, lib: &mut library::Library) -> Result<PortableSyncResult, String> {
        let Self {
            games,
            mut state,
            mut result,
        } = self;
        if result.added_games + result.updated_games > 0 {
            state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
            commit_games(data, lib, games, &state, save_sync_state_unlocked)?;
        } else {
            save_sync_state_unlocked(data, &state).map_err(|e| e.to_string())?;
        }
        result.portable_settings = state.portable.settings;
        Ok(result)
    }
}

// Keep pending intact and publish new identities first. If interrupted after
// library.json is replaced, retry can still match every unlinked game.
fn commit_games(
    data: &Path,
    lib: &mut library::Library,
    mut games: Vec<LibraryGame>,
    state: &SyncLocalState,
    mut save_state: impl FnMut(&Path, &SyncLocalState) -> io::Result<()>,
) -> Result<(), String> {
    let mut previous = None;
    if games.len() > lib.games.len() {
        let original = load_sync_state_unlocked(data)?;
        let mut staged = original.clone();
        for game in &games[lib.games.len()..] {
            if let Some(key) = state.work_key_overrides.get(&game.id) {
                staged
                    .work_key_overrides
                    .insert(game.id.clone(), key.clone());
            }
            if let Some(hash) = state.portable.fingerprints.get(&game.id) {
                staged
                    .portable
                    .fingerprints
                    .insert(game.id.clone(), hash.clone());
            }
        }
        save_state(data, &staged).map_err(|e| e.to_string())?;
        previous = Some(original);
    }
    std::mem::swap(&mut games, &mut lib.games);
    let error = match lib.save() {
        Err(e) => {
            lib.games = games;
            e
        }
        Ok(()) => match save_state(data, state) {
            Ok(()) => return Ok(()),
            Err(e) => {
                lib.games = games;
                lib.save()
                    .map_err(|rollback| format!("{e}. Library rollback failed: {rollback}"))?;
                e
            }
        },
    };
    if let Some(previous) = previous {
        save_state(data, &previous)
            .map_err(|rollback| format!("{error}. Identity rollback failed: {rollback}"))?;
    }
    Err(error.to_string())
}

pub(crate) fn apply_pending(app: &AppHandle) -> Result<(), String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    if !load_sync_state(&data)?.portable.pending.is_empty() {
        let applied = apply(
            &data,
            &app.state::<Mutex<library::Library>>(),
            &app.state::<Activity>(),
            &[],
        )?;
        #[cfg(windows)]
        if applied.is_some_and(|res| res.added_games > 0 || res.updated_games > 0) {
            crate::game_windows::tray::refresh(app);
        }
        #[cfg(not(windows))]
        let _ = applied;
    }
    Ok(())
}

pub(super) fn read(
    data: &Path,
    t: &dyn SyncTransport,
    out: &mut Vec<DeviceHeadsDoc>,
) -> Result<(), String> {
    if !t.protected() {
        return Ok(());
    }
    let own = load_or_create_device_identity(data)
        .map_err(|e| e.to_string())?
        .device_id;
    let mut cache = load_sync_state(data)?.remote_head_cache;
    for doc in fetch_all_device_heads(t, &own, false, &mut cache)? {
        stage(data, t, &doc)?;
        out.push(doc)
    }
    Ok(())
}

pub(super) fn send(
    data: &Path,
    t: &dyn SyncTransport,
    games: &[LibraryGame],
) -> Result<(), String> {
    if !t.protected() {
        return Ok(());
    }
    let own = load_or_create_device_identity(data).map_err(|e| e.to_string())?;
    let mut state = load_sync_state(data)?;
    let mut doc = fetch_self_device_heads(t, &own, &mut state.remote_head_cache)?;
    let key = cache_key(t.transport_id(), &own.device_id);
    let seen = Seen::of(state.remote_head_cache.get(&key));
    let local = build_local_device_heads_doc(data, games)?;
    let before = (doc.play_history.clone(), doc.subtitles.clone());
    doc.play_history = local.play_history;
    doc.subtitles = local.subtitles;
    let changed = project(&mut doc, &load_sync_state(data)?, true);
    if !changed && before.0 == doc.play_history && before.1 == doc.subtitles {
        return Ok(());
    }
    upload(data, t, &doc)?;
    with_sync_state_mut(data, |state| {
        if state.portable.disabled {
            doc.portable_library.clear();
            doc.portable_settings = Default::default()
        }
        state.local_head_seq = state.local_head_seq.max(doc.seq).saturating_add(1);
        doc.seq = state.local_head_seq;
        doc.updated_at = library::now();
    })?;
    validate(&doc)?;
    match t.put_device_heads(&doc, seen)? {
        HeadPut::Changed => Err("Repository changed during publication".into()),
        _ => Ok(()),
    }
}

enum Operation {
    State,
    Publish(PortableSettingsInput),
    Pull(Option<String>),
}

#[derive(Default)]
struct Sources {
    docs: Vec<DeviceHeadsDoc>,
    older_peers: Vec<String>,
    reachable: usize,
    errors: Vec<String>,
}

impl Sources {
    fn pull_peer(&mut self, data: &Path, id: &str) -> Result<(), String> {
        let (t, supported) = crate::sync_lan::LanPeerTransport::for_portable(data, id)?;
        let start = self.docs.len();
        read(data, &t, &mut self.docs)?;
        self.reachable += 1;
        // Builds predating the flag may already publish library entries.
        if !supported
            && self.docs[start..]
                .iter()
                .all(|d| d.portable_library.is_empty())
        {
            self.older_peers.push(t.peer_device_name().to_owned());
        }
        Ok(())
    }

    fn pull_all(&mut self, data: &Path) -> Result<(), String> {
        let cfg = crate::sync_lan::load_lan_config(data)?;
        if cfg.enabled {
            for peer in cfg.peers {
                if let Err(e) = self.pull_peer(data, &peer.device_id)
                    && e != "network_unreachable"
                {
                    self.errors.push(e);
                }
            }
        }
        self.errors
            .extend(crate::sync_cloud::portable_sources(data, false, |t| {
                read(data, t, &mut self.docs)?;
                self.reachable += 1;
                Ok(())
            })?);
        Ok(())
    }
}

fn run(app: AppHandle, operation: Operation) -> Result<PortableSyncResult, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let store = app.state::<Mutex<library::Library>>();
    let mut sources = Sources::default();
    if !load_sync_state(&data)?.portable.disabled {
        match operation {
            Operation::State => {}
            Operation::Pull(Some(id)) => sources.pull_peer(&data, &id)?,
            Operation::Pull(None) => sources.pull_all(&data)?,
            Operation::Publish(input) => {
                with_sync_state_mut(&data, |state| {
                    state.portable.settings.ingest(input, library::now())?;
                    state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
                    Ok::<_, String>(())
                })??;
                let games = store.lock().unwrap().games.clone();
                capture(&data, &games, true)?;
                sources
                    .errors
                    .extend(crate::sync_cloud::portable_sources(&data, true, |t| {
                        send(&data, t, &games)
                    })?);
            }
        }
    }
    let mut result = apply(&data, &store, &app.state::<Activity>(), &sources.docs)?
        .ok_or("Portable library update deferred because the library is busy or changed")?;
    #[cfg(windows)]
    if result.added_games > 0 || result.updated_games > 0 {
        crate::game_windows::tray::refresh(&app);
    }
    result.older_peers = sources.older_peers;
    result.reachable_sources = sources.reachable;
    result.errors = sources.errors;
    Ok(result)
}

#[tauri::command]
pub(crate) async fn save_sync_portable_state(app: AppHandle) -> Result<PortableSyncResult, String> {
    tauri::async_runtime::spawn_blocking(move || run(app, Operation::State))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) async fn save_sync_portable_publish(
    app: AppHandle,
    settings: PortableSettingsInput,
) -> Result<PortableSyncResult, String> {
    tauri::async_runtime::spawn_blocking(move || run(app, Operation::Publish(settings)))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) async fn save_sync_pull_portable(
    app: AppHandle,
    peer_id: Option<String>,
) -> Result<PortableSyncResult, String> {
    tauri::async_runtime::spawn_blocking(move || run(app, Operation::Pull(peer_id)))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) fn save_sync_set_library_sync_enabled(
    app: AppHandle,
    enabled: bool,
) -> Result<(), String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    with_sync_state_mut(&data, |state| {
        state.portable.disabled = !enabled;
        if !enabled {
            state.portable.pending.clear();
        }
        state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
    })
}

// spec: HOST-SAVE-8 HOST-SAVE-10 HOST-SAVE-22
#[test]
fn independent_edits_and_bounded_projection() {
    let mut old = Entry {
        title: "Local".into(),
        title_updated_at: 30,
        nsfw: true,
        nsfw_updated_at: 20,
        ..Default::default()
    };
    let new = Entry {
        title: "Remote".into(),
        title_updated_at: 10,
        nsfw_updated_at: 50,
        favorite: true,
        favorite_updated_at: 40,
        updated_at: 50,
        ..Default::default()
    };
    old.merge(&new);
    assert_eq!(old.title, "Local");
    assert!(old.favorite && !old.nsfw);
    let rows = bounded(
        (0..1000)
            .map(|n| {
                (
                    format!("vndb:v{n}"),
                    Entry {
                        title: "a".repeat(1024),
                        ..Default::default()
                    },
                )
            })
            .collect(),
    );
    assert!(!rows.is_empty() && rows.len() < 1000 && fits(&rows, LIBRARY_LIMIT));
}

// spec: HOST-SAVE-8 HOST-SAVE-12
#[test]
fn portable_apply_defers_and_rolls_back_before_retry() {
    let data = std::env::temp_dir().join(new_random_id("portable"));
    fs::create_dir_all(&data).unwrap();
    let store = Mutex::new(library::Library::load(data.clone()).unwrap());
    let activity = Activity::default();
    let entry = Entry {
        title: "Title".into(),
        exe: "test.exe".into(),
        codepage: 932,
        exe_fingerprint: Some("a".repeat(64)),
        ..Default::default()
    };
    let key = "manual:1";
    with_sync_state_mut(&data, |s| {
        s.portable.pending.insert(key.into(), entry);
    })
    .unwrap();
    let busy = activity.acquire().unwrap();
    assert!(apply(&data, &store, &activity, &[]).unwrap().is_none());
    drop(busy);
    let original = load_sync_state(&data).unwrap();
    assert!(original.portable.pending.contains_key(key));
    {
        let _lease = activity.acquire().unwrap();
        let mut lib = store.lock().unwrap();
        assert!(lib.games.is_empty());
        lib.save().unwrap();
        let _guard = lock_sync_state();
        let mut next = original.clone();
        next.portable.pending.clear();
        next.work_key_overrides.insert("new".into(), key.into());
        next.portable
            .fingerprints
            .insert("new".into(), "a".repeat(64));
        let game = LibraryGame {
            id: "new".into(),
            ..Default::default()
        };
        let error = commit_games(&data, &mut lib, vec![game], &next, |dir, state| {
            if state.portable.pending.is_empty() {
                let staged = load_sync_state_unlocked(dir).unwrap();
                assert_eq!(staged.work_key_overrides["new"], key);
                assert_eq!(staged.portable.fingerprints["new"], "a".repeat(64));
                return Err(io::Error::other("state write failed"));
            }
            save_sync_state_unlocked(dir, state)
        })
        .unwrap_err();
        assert_eq!(error, "state write failed");
        assert!(lib.games.is_empty());
        assert!(
            library::Library::load(data.clone())
                .unwrap()
                .games
                .is_empty()
        );
    }
    assert_eq!(load_sync_state(&data).unwrap(), original);
    let tmp = data.join("library.json.tmp");
    fs::create_dir(&tmp).unwrap();
    assert!(apply(&data, &store, &activity, &[]).is_err());
    assert!(store.lock().unwrap().games.is_empty());
    assert_eq!(load_sync_state(&data).unwrap(), original);
    fs::remove_dir(tmp).unwrap();
    assert_eq!(
        apply(&data, &store, &activity, &[])
            .unwrap()
            .unwrap()
            .added_games,
        1
    );
    assert!(load_sync_state(&data).unwrap().portable.pending.is_empty());
    assert_eq!(library::Library::load(data.clone()).unwrap().games.len(), 1);
    fs::remove_dir_all(data).unwrap();
}

// spec: HOST-SAVE-8
#[test]
fn portable_capture_cannot_overwrite_a_concurrent_edit() {
    let data = std::env::temp_dir().join(new_random_id("edit"));
    fs::create_dir_all(&data).unwrap();
    let mut lib = library::Library::load(data.clone()).unwrap();
    lib.games.push(LibraryGame {
        id: "local".into(),
        title: "Before".into(),
        exe: "game.exe".into(),
        codepage: 932,
        ..Default::default()
    });
    set_work_key_override(&data, "local", Some("manual:1")).unwrap();
    let activity = Activity::default();
    let lease = activity.acquire().unwrap();
    let games = lib.games.clone();
    capture(&data, &games, true).unwrap();
    with_sync_state_mut(&data, |s| {
        s.portable.pending.insert(
            "manual:1".into(),
            Entry {
                title: "Remote".into(),
                title_updated_at: 10,
                ..Default::default()
            },
        );
    })
    .unwrap();
    lib.games[0].title = "Local edit".into();
    lib.save().unwrap();
    let store = Mutex::new(lib);
    assert!(
        apply_snapshot(&data, &store, games, &[], &lease)
            .unwrap()
            .is_none()
    );
    assert_eq!(store.lock().unwrap().games[0].title, "Local edit");
    assert!(
        load_sync_state(&data)
            .unwrap()
            .portable
            .pending
            .contains_key("manual:1")
    );
    fs::remove_dir_all(data).unwrap();
}
