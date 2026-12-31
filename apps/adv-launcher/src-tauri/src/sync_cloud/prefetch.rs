//! Idle reads warm immutable content only. Heads guide the pass but never
//! acknowledge delivery, change local lineage or initialize a repository.
use super::*;
use crate::save_sync::portable::{self, Downloaded};
use crate::{game_storage::Activity, save_sets::CasStore};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Instant;
use tauri::Manager;

const MAX_GAMES: usize = 5;
const MAX_BYTES: usize = 32 << 20;
const TIME: Duration = Duration::from_secs(8);

struct Budget {
    activity: Activity,
    deadline: Instant,
    remaining: AtomicUsize,
}

impl Budget {
    fn available(&self) -> bool {
        !self.activity.is_busy()
            && Instant::now() < self.deadline
            && self.remaining.load(Ordering::Relaxed) > 0
    }
}

// Bound ciphertext and metadata before decoding. Never hold a gameplay
// lease over a network call. Stop between requests if activity starts.
pub(super) struct Reader {
    inner: Box<dyn RepositoryStore>,
    data: PathBuf,
    dir: PathBuf,
    backend: CloudBackendConfig,
    budget: Arc<Budget>,
}

// Do not replay repository changes from an idle read. A retired slot may
// still have files on disk after its membership has been withdrawn.
fn active_config(data: &Path, dir: &Path) -> Option<CloudConfig> {
    let id = if dir == data {
        None
    } else {
        Some(dir.file_name()?.to_str()?)
    };
    if profiles::selected_readonly(data, id).ok()? != dir {
        return None;
    }
    let cfg = read_config(dir);
    (cfg.enabled && !cfg.paused).then_some(cfg)
}

impl Reader {
    pub(super) fn page_limit(&self) -> Result<usize, String> {
        self.check()?;
        Ok(MAX_META_RESPONSE_BYTES.min(self.budget.remaining.load(Ordering::Relaxed)))
    }

    pub(super) fn charge(&self, bytes: usize) {
        #[allow(deprecated)] // try_update is unavailable on the launcher's Rust 1.90 minimum.
        let _ = self
            .budget
            .remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                Some(left.saturating_sub(bytes))
            });
    }

    fn check(&self) -> Result<(), String> {
        let _guard = lock_cloud_state();
        if !self.budget.available()
            || !active_config(&self.data, &self.dir).is_some_and(|cfg| cfg.backend == self.backend)
        {
            return Err("idle transfer stopped".into());
        }
        Ok(())
    }
}

impl RepositoryStore for Reader {
    fn transport_id(&self) -> &str {
        self.inner.transport_id()
    }
    fn get(&self, key: &str, tag: Option<&str>, limit: usize) -> Result<ObjectGet, String> {
        self.check()?;
        let left = &self.budget.remaining;
        let max = limit.min(left.load(Ordering::Relaxed));
        let object = self.inner.get(key, tag, max)?;
        if let ObjectGet::Found { bytes, .. } = &object {
            self.charge(bytes.len());
        }
        Ok(object)
    }
    fn list_child_dirs(&self, prefix: &str) -> Result<Vec<String>, String> {
        self.check()?;
        self.inner.list_idle(prefix, self)
    }
    fn put(&self, _: &str, _: &[u8], _: &str) -> Result<Option<String>, String> {
        Err("read only".into())
    }
    fn put_if(
        &self,
        _: &str,
        _: &[u8],
        _: &str,
        _: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        Err("read only".into())
    }
    fn exists(&self, _: &str) -> Result<bool, String> {
        Err("read only".into())
    }
    fn probe_auth_readonly(&self) -> Result<(), String> {
        Err("read only".into())
    }
}

fn warm(
    data: &Path,
    source: &dyn SyncTransport,
    work: &str,
    head: &save_sync::RemoteSetHead,
    budget: &Budget,
) -> Result<(), String> {
    let cas = CasStore::new(data);
    let primary = (head.head_rev.as_str(), Some(head.content_digest.as_str()));
    let pins = head
        .pinned_revs
        .iter()
        .filter(|id| **id != head.head_rev)
        .map(|id| (id.as_str(), None));
    for (id, digest) in std::iter::once(primary).chain(pins) {
        if !budget.available() {
            break;
        }
        let cached = save_sync::load_cached_remote_revision(data, id);
        let fresh = cached.is_none();
        let rev = match cached {
            Some(rev) => rev,
            None => source.get_revision(id)?.ok_or("missing revision")?,
        };
        if !rev.matches_head(id, work, &head.sync_set_id, digest) {
            return Err("unexpected revision".into());
        }
        save_sync::validate_remote_revision(&rev)?;
        for file in rev.groups.iter().flat_map(|g| &g.files) {
            if !budget.available() {
                return Ok(());
            }
            if !cas.has_valid_blob(&file.sha256) {
                if file.size > budget.remaining.load(Ordering::Relaxed) as u64 {
                    return Ok(());
                }
                let bytes = source.get_blob(&file.sha256)?;
                if budget.activity.is_busy() || Instant::now() >= budget.deadline {
                    return Ok(());
                }
                cas.put_raw_blob(&file.sha256, &bytes)?;
            }
        }
        if fresh && budget.available() {
            save_sync::store_cached_remote_revision(data, &rev)?;
        }
    }
    Ok(())
}

fn inspect(
    data: &Path,
    dir: &Path,
    works: &[String],
    own: &str,
    budget: &Arc<Budget>,
    metadata: &mut Vec<Downloaded>,
) -> Result<(), String> {
    let (cfg, sec) = {
        let _guard = lock_cloud_state();
        let Some(cfg) = active_config(data, dir) else {
            return Ok(());
        };
        let sec = secrets_for_backend(&cfg.backend, &load_cloud_secrets_unlocked(dir)?.0);
        (cfg, sec)
    };
    let timeout = Duration::from_secs(2);
    let reader = Reader {
        inner: open_store(data, &cfg, &sec, timeout, timeout)?,
        budget: budget.clone(),
        data: data.to_owned(),
        dir: dir.to_owned(),
        backend: cfg.backend.clone(),
    };
    let source = RepositoryTransport::new(
        Box::new(reader),
        None,
        cfg.known_repo_id,
        cfg.encrypt,
        sec.passphrase.clone(),
    );
    source.ensure_existing_repo()?;
    for device in source
        .list_devices()?
        .into_iter()
        .filter(|id| id != own)
        .take(32)
    {
        if !budget.available() {
            break;
        }
        let HeadFetchResult::Fetched { doc, .. } = source.get_device_heads(&device, None)? else {
            continue;
        };
        save_sync::validate_device_heads(&doc, &device)?;
        if let Ok(Some(packet)) = portable::download(data, &source, &doc) {
            metadata.push(packet);
        }
        for work in works {
            if let Some(sets) = doc.works.get(work) {
                for head in sets.values().filter(|head| head.deleted_at.is_none()) {
                    if !budget.available() {
                        return Ok(());
                    }
                    warm(data, &source, work, head, budget)?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn pass(
    data: &Path,
    games: &[LibraryGame],
    activity: &Activity,
    count: usize,
    bytes: usize,
) -> Result<Vec<Downloaded>, String> {
    let mut metadata = Vec::new();
    let budget = Arc::new(Budget {
        activity: activity.clone(),
        deadline: Instant::now() + TIME,
        remaining: AtomicUsize::new(bytes),
    });
    if !budget.available()
        || profiles::selected_readonly(data, None).is_err()
        || !profiles::has_active(data, &read_config(data))
    {
        return Ok(metadata);
    }
    let state = save_sync::load_sync_state(data)?;
    let own = save_sync::load_or_create_device_identity(data)
        .map_err(|e| e.to_string())?
        .device_id;
    let mut recent: Vec<_> = games
        .iter()
        .filter(|g| g.setup.is_none() && g.offline.is_none())
        .collect();
    recent.sort_by_key(|g| std::cmp::Reverse(g.last_played));
    let mut works = vec![];
    for game in recent {
        if works.len() == count || !budget.available() {
            break;
        }
        if !game.folder.as_os_str().is_empty()
            && game.folder.join(&game.exe).is_file()
            && let Some(key) = save_sync::resolve_work_key(game, &state, &own, None)
            && !works.contains(&key)
        {
            works.push(key);
        }
    }
    if !works.is_empty() || portable::enabled(&state) {
        for dir in std::iter::once(data.to_owned()).chain(profiles::directories(data)?) {
            if !budget.available() {
                break;
            }
            let _ = inspect(data, &dir, &works, &own, &budget, &mut metadata);
        }
    }
    Ok(metadata)
}

pub(crate) fn prefetch_recent_games(app: &tauri::AppHandle) -> Result<(), String> {
    static RUNNING: Mutex<()> = Mutex::new(());
    let Ok(_guard) = RUNNING.try_lock() else {
        return Ok(());
    };
    let activity = app.state::<Activity>();
    if activity.is_busy() {
        return Ok(());
    }
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app
        .state::<Mutex<library::Library>>()
        .lock()
        .unwrap()
        .games
        .clone();
    let packets = pass(&data, &games, &activity, MAX_GAMES, MAX_BYTES)?;
    for packet in packets {
        packet.store(&data)?;
    }
    if !activity.is_busy() {
        portable::apply_pending(app)?;
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn save_sync_cloud_prefetch(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || prefetch_recent_games(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
pub(super) const PAGE: &[u8] =
    b"<IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken>";

#[cfg(test)]
pub(super) fn test_listing(store: S3Store, dir: PathBuf) {
    let cfg = CloudConfig {
        enabled: true,
        ..Default::default()
    };
    write_json_atomic(&cloud_config_path(&dir), &cfg).unwrap();
    let mut reader = Reader {
        data: dir.clone(),
        backend: cfg.backend,
        inner: Box::new(store),
        dir,
        budget: Arc::new(Budget {
            activity: Activity::default(),
            deadline: Instant::now() + TIME,
            remaining: AtomicUsize::new(PAGE.len()),
        }),
    };
    assert_eq!(
        reader.list_child_dirs("devices/").unwrap_err(),
        "idle transfer stopped"
    );
    assert_eq!(
        reader.budget.remaining.swap(MAX_BYTES, Ordering::Relaxed),
        0
    );
    let lease = reader.budget.activity.acquire().unwrap();
    assert!(reader.inner.list_idle("devices/", &reader).is_err());
    drop(lease);
    Arc::get_mut(&mut reader.budget).unwrap().deadline = Instant::now();
    assert!(reader.inner.list_idle("devices/", &reader).is_err());
}

// spec: HOST-SAVE-22
#[test]
fn idle_budget_saturates_and_retired_slots_stop_reads() {
    let data = std::env::temp_dir().join(new_random_id("idle"));
    let dir = profiles::base(&data).join("slot_test");
    let path = cloud_config_path(&dir);
    let mut cfg = CloudConfig {
        enabled: true,
        ..Default::default()
    };
    write_json_atomic(&path, &cfg).unwrap();
    write_json_atomic(&profiles::index(&data), &["slot_test"]).unwrap();
    let reader = Reader {
        inner: Box::new(directory::DirectoryStore::new(&dir, "test").unwrap()),
        data: data.clone(),
        dir,
        backend: cfg.backend.clone(),
        budget: Arc::new(Budget {
            activity: Activity::default(),
            deadline: Instant::now() + TIME,
            remaining: AtomicUsize::new(3),
        }),
    };
    reader.check().unwrap();
    reader.charge(4);
    reader.charge(1);
    assert!(reader.check().is_err());
    assert_eq!(reader.budget.remaining.swap(10, Ordering::Relaxed), 0);
    cfg.enabled = false;
    write_json_atomic(&path, &cfg).unwrap();
    assert!(reader.check().is_err());
    fs::remove_file(&path).unwrap();
    assert!(reader.check().is_err());
    cfg.enabled = true;
    write_json_atomic(&path, &cfg).unwrap();
    reader.check().unwrap();
    let journal = profiles::base(&data).join("promotion.json");
    fs::write(&journal, b"pending").unwrap();
    assert!(reader.check().is_err());
    fs::remove_file(journal).unwrap();
    fs::remove_file(profiles::index(&data)).unwrap();
    assert!(reader.check().is_err());
    drop(reader);
    fs::remove_dir_all(data).unwrap();
}
