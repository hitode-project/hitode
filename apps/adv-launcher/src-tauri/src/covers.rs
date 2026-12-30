//! Local cover image storage outside `library.json`.
//!
//! Covers are stored as raw binary image files under `<app_data_dir>/covers/`
//! and served to the webview through the custom `cover` URI scheme, avoiding
//! Base64 inflation and repeated full-image rewrites in `library.json`.
use crate::cover_upscale::{Threshold, needs_upscale};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

// Some metadata jobs release the library lock between saving an image and
// linking it. Orphan cleanup must not run in that interval.
pub(crate) static PENDING_ARTWORK: std::sync::RwLock<()> = std::sync::RwLock::new(());
pub(crate) const DIR: &str = "covers";
pub(crate) const UPSCALED_DIR: &str = "upscaled";
pub(crate) const UPSCALED_FILTERS: &[&str] = &[
    "anime4k",
    "cunny",
    "artcnn",
    "k7",
    "fdat-denoise",
    "fdat-detail",
];
pub(crate) const MAX_COVER_BYTES: usize = 2 * 1024 * 1024;
const PREFIXES: &[&str] = &[
    "cover://localhost/",
    "http://cover.localhost/",
    "https://cover.localhost/",
];

pub(crate) fn directory(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(DIR)
}

pub(crate) fn valid_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && stem.len() <= 64
        && stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && matches!(ext, "jpg" | "png" | "webp")
}

pub(crate) fn content_type(name: &str) -> Option<&'static str> {
    if !valid_name(name) {
        return None;
    }
    match name.rsplit_once('.')?.1 {
        "jpg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub(crate) fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

pub(crate) fn validate(mime: &str, bytes: &[u8]) -> Result<(), String> {
    let valid = match mime {
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    };
    if !valid || bytes.len() > MAX_COVER_BYTES {
        return Err("Invalid or oversized cover".into());
    }
    Ok(())
}

/// Converts a stored cover filename into the platform's custom-protocol URL.
pub(crate) fn url_for(value: &str) -> String {
    let name = normalize_stored(value);
    if !valid_name(&name) {
        return value.to_owned();
    }
    #[cfg(any(target_os = "android", target_os = "windows"))]
    return format!("http://cover.localhost/{name}");
    #[cfg(not(any(target_os = "android", target_os = "windows")))]
    format!("cover://localhost/{name}")
}

pub(crate) fn is_upscale_filter(filter: &str) -> bool {
    UPSCALED_FILTERS.contains(&filter)
}

pub(crate) fn stem_of(name: &str) -> Option<&str> {
    if !valid_name(name) {
        return None;
    }
    Some(name.rsplit_once('.')?.0)
}

/// Derived cache filename for an upscaled copy of `original_name`.
pub(crate) fn upscaled_cache_name(original_name: &str) -> Option<String> {
    Some(format!("{}.jpg", stem_of(original_name)?))
}

pub(crate) fn upscaled_path(
    app_data_dir: &Path,
    filter: &str,
    cache_name: &str,
) -> Option<PathBuf> {
    if !is_upscale_filter(filter) || !valid_name(cache_name) {
        return None;
    }
    Some(
        directory(app_data_dir)
            .join(UPSCALED_DIR)
            .join(filter)
            .join(cache_name),
    )
}

pub(crate) fn upscaled_url_for(filter: &str, cache_name: &str) -> Option<String> {
    if !is_upscale_filter(filter) || !valid_name(cache_name) {
        return None;
    }
    #[cfg(any(target_os = "android", target_os = "windows"))]
    return Some(format!(
        "http://cover.localhost/{UPSCALED_DIR}/{filter}/{cache_name}"
    ));
    #[cfg(not(any(target_os = "android", target_os = "windows")))]
    Some(format!(
        "cover://localhost/{UPSCALED_DIR}/{filter}/{cache_name}"
    ))
}

/// Strips a `cover` protocol prefix back to the bare filename stored in `library.json`.
pub(crate) fn normalize_stored(value: &str) -> String {
    for prefix in PREFIXES {
        if let Some(rest) = value.strip_prefix(prefix)
            && valid_name(rest)
        {
            return rest.to_owned();
        }
    }
    value.to_owned()
}

/// Reads the pixel dimensions of a stored cover from its header without decoding.
pub(crate) fn dimensions(app_data_dir: &Path, stored: &str) -> Option<[u32; 2]> {
    let name = normalize_stored(stored);
    if !valid_name(&name) {
        return None;
    }
    let size = imagesize::size(directory(app_data_dir).join(name)).ok()?;
    Some([
        u32::try_from(size.width).ok()?,
        u32::try_from(size.height).ok()?,
    ])
}

/// Matches frontend `MELT_RATIO` (1.2): a default cover wider than 1.2:1
/// already melts naturally in Immersive mode and does not need a fallback banner.
pub(crate) fn is_wide_file(app_data_dir: &Path, stored: &str) -> bool {
    dimensions(app_data_dir, stored).is_some_and(|[w, h]| h > 0 && (w as f64) > (h as f64) * 1.2)
}

/// Stores raw image bytes under `<app_data_dir>/covers/` and returns the filename.
pub(crate) fn store(
    app_data_dir: &Path,
    vn_id: &str,
    mime: &str,
    bytes: &[u8],
) -> io::Result<String> {
    let ext = extension_for_mime(mime)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unsupported cover format"))?;
    if bytes.is_empty() || bytes.len() > MAX_COVER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid cover size",
        ));
    }
    let prefix: String = vn_id
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .take(24)
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    let prefix = if prefix.is_empty() {
        "cover"
    } else {
        prefix.as_str()
    };
    let digest = Sha256::digest(bytes);
    let mut hash = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(hash, "{byte:02x}");
    }
    let name = format!("{prefix}-{hash}.{ext}");
    let dir = directory(app_data_dir);
    fs::create_dir_all(&dir)?;
    #[cfg(target_os = "ios")]
    crate::game_storage::exclude_from_backup(&dir);
    let target = dir.join(&name);
    if fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file()) {
        return Ok(name);
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let write = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, &target));
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write?;
    Ok(name)
}

/// Migrates a legacy `data:image/...;base64,...` string into a cover file.
pub(crate) fn migrate_data_uri(app_data_dir: &Path, vn_id: &str, value: &str) -> Option<String> {
    let rest = value.strip_prefix("data:")?;
    let (header, encoded) = rest.split_once(',')?;
    let mime = header.strip_suffix(";base64")?;
    extension_for_mime(mime)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    store(app_data_dir, vn_id, mime, &bytes).ok()
}

/// Reads a validated cover image file for the `cover` URI scheme without following symlinks.
pub(crate) fn read_for_protocol(
    app_data_dir: &Path,
    request_path: &str,
) -> Option<(&'static str, Vec<u8>)> {
    let trimmed = request_path.trim_start_matches('/');
    let dir = directory(app_data_dir);
    if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let (mime, path) = if let Some(rest) = trimmed.strip_prefix("upscaled/") {
        let (filter, cache_name) = rest.split_once('/')?;
        if !is_upscale_filter(filter) || cache_name.contains('/') {
            return None;
        }
        let mime = content_type(cache_name)?;
        let upscaled_root = dir.join(UPSCALED_DIR);
        if !fs::symlink_metadata(&upscaled_root).is_ok_and(|meta| meta.is_dir()) {
            return None;
        }
        let filter_dir = upscaled_root.join(filter);
        if !fs::symlink_metadata(&filter_dir).is_ok_and(|meta| meta.is_dir()) {
            return None;
        }
        (mime, filter_dir.join(cache_name))
    } else {
        let mime = content_type(trimmed)?;
        (mime, dir.join(trimmed))
    };
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_COVER_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some((mime, bytes))
}

/// Removes a cover file immediately when no remaining library game references it.
pub(crate) fn remove_if_unused(app_data_dir: &Path, value: &str, referenced: &HashSet<String>) {
    let name = normalize_stored(value);
    if !valid_name(&name) || referenced.contains(&name) {
        return;
    }
    let dir = directory(app_data_dir);
    if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let path = dir.join(&name);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        let _ = fs::remove_file(path);
    }
    let Some(stem) = stem_of(&name) else {
        return;
    };
    if referenced.iter().any(|r| stem_of(r) == Some(stem)) {
        return;
    }
    let cache_name = format!("{stem}.jpg");
    let upscaled_root = dir.join(UPSCALED_DIR);
    if !fs::symlink_metadata(&upscaled_root).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    for &filter in UPSCALED_FILTERS {
        let filter_dir = upscaled_root.join(filter);
        if !fs::symlink_metadata(&filter_dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let cached = filter_dir.join(&cache_name);
        if fs::symlink_metadata(&cached).is_ok_and(|meta| meta.is_file()) {
            let _ = fs::remove_file(cached);
        }
    }
}

#[derive(serde::Deserialize)]
struct Plan {
    filter: String,
    threshold: Threshold,
}

#[derive(Default, serde::Deserialize)]
pub(crate) struct Policy {
    default: Option<Plan>,
    overrides: HashMap<String, Option<Plan>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Measure,
    Smart,
    All,
    Filter(String),
    Game { id: String, remove: bool },
}

#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Storage {
    original_bytes: u64,
    unused_bytes: u64,
    pub(crate) model_bytes: u64,
    filters: std::collections::BTreeMap<&'static str, u64>,
    reclaimable: u64,
    freed: u64,
    removed: Vec<String>,
}

fn visit_files(
    dir: &Path,
    mut visit: impl FnMut(&str, fs::DirEntry) -> io::Result<()>,
) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(name) = entry.file_name().to_str()
        {
            visit(name, entry)?;
        }
    }
    Ok(())
}

/// Check every owner of a shared image, including archived play records.
/// A missing or unreadable header cannot prove that a cached image is redundant.
fn needed(dir: &Path, owners: &[(&str, &str)], filter: &str, policy: &Policy) -> bool {
    owners.iter().any(|(id, name)| {
        let plan = policy.overrides.get(*id).unwrap_or(&policy.default);
        let Some(plan) = plan else { return false };
        if plan.filter != filter {
            return false;
        }
        let path = directory(dir).join(name);
        !fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
            || dimensions(dir, name).is_none_or(|[w, h]| needs_upscale(w, h, plan.threshold))
    })
}

pub(crate) fn storage<'a>(
    dir: &Path,
    references: impl Iterator<Item = (&'a str, String)>,
    policy: &Policy,
    action: Action,
) -> io::Result<Storage> {
    if let Action::Filter(filter) = &action
        && !is_upscale_filter(filter)
    {
        return Err(io::Error::other("Unknown cover filter"));
    }
    let refs: Vec<_> = references.collect();
    let names: HashSet<_> = refs.iter().map(|(_, name)| name.as_str()).collect();
    let mut owners: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for (id, name) in &refs {
        if let Some(stem) = stem_of(name) {
            owners.entry(stem).or_default().push((id, name));
        }
    }
    if let Action::Game { id, remove } = &action {
        // The editor only needs a handful of paths, even in a large library.
        let stems = owners
            .into_iter()
            .filter_map(|(stem, refs)| refs.iter().all(|(owner, _)| *owner == id).then_some(stem));
        return game_storage(dir, stems, *remove);
    }
    scan(dir, &names, &owners, Some(policy), action)
}

fn game_storage<'a>(
    dir: &Path,
    stems: impl Iterator<Item = &'a str>,
    remove: bool,
) -> io::Result<Storage> {
    let mut summary = Storage::default();
    let root = directory(dir);
    let upscaled = root.join(UPSCALED_DIR);
    if !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
        || !fs::symlink_metadata(&upscaled).is_ok_and(|m| m.is_dir())
    {
        return Ok(summary);
    }
    for stem in stems {
        for &filter in UPSCALED_FILTERS {
            let folder = upscaled.join(filter);
            if !fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let path = folder.join(format!("{stem}.jpg"));
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            summary.cache(&path, filter, stem, meta.len(), remove, false)?;
        }
    }
    Ok(summary)
}

impl Storage {
    fn cache(
        &mut self,
        path: &Path,
        filter: &'static str,
        stem: &str,
        bytes: u64,
        remove: bool,
        unused: bool,
    ) -> io::Result<()> {
        if remove {
            fs::remove_file(path)?;
            self.freed += bytes;
            if !stem.is_empty() {
                self.removed.push(format!("{filter}/{stem}"));
            }
        } else {
            *self.filters.entry(filter).or_default() += bytes;
            if unused {
                self.reclaimable += bytes;
            }
        }
        Ok(())
    }
}

fn scan(
    dir: &Path,
    names: &HashSet<&str>,
    owners: &HashMap<&str, Vec<(&str, &str)>>,
    policy: Option<&Policy>,
    action: Action,
) -> io::Result<Storage> {
    let root = directory(dir);
    let mut summary = Storage::default();
    visit_files(&root, |name, entry| {
        if names.contains(name) {
            summary.original_bytes += entry.metadata()?.len();
        } else if valid_name(name) || name.ends_with(".tmp") {
            let bytes = entry.metadata()?.len();
            if matches!(action, Action::Smart) {
                fs::remove_file(entry.path())?;
                summary.freed += bytes;
            } else {
                summary.unused_bytes += bytes;
                summary.reclaimable += bytes;
            }
        }
        Ok(())
    })?;
    let upscaled = root.join(UPSCALED_DIR);
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir())
        || !fs::symlink_metadata(&upscaled).is_ok_and(|m| m.is_dir())
    {
        return Ok(summary);
    }
    for &filter in UPSCALED_FILTERS {
        let folder = upscaled.join(filter);
        visit_files(&folder, |name, entry| {
            let temp = name.ends_with(".tmp");
            let stem = match stem_of(name) {
                Some(stem) => stem,
                None if temp => "",
                None => return Ok(()),
            };
            let refs = owners.get(stem);
            let unused =
                refs.is_none_or(|refs| policy.is_some_and(|p| !needed(dir, refs, filter, p)));
            let remove = match &action {
                Action::Measure => false,
                Action::Smart => unused,
                Action::All => true,
                Action::Filter(selected) => filter == selected,
                Action::Game { .. } => unreachable!(),
            };
            summary.cache(
                &entry.path(),
                filter,
                stem,
                entry.metadata()?.len(),
                remove,
                unused,
            )
        })?;
    }
    Ok(summary)
}

/// Startup has no webview policy. Keep all variants of referenced originals.
pub(crate) fn prune_orphans(dir: &Path, referenced: &HashSet<String>) -> io::Result<()> {
    orphan_bytes(dir, referenced, true).map(|_| ())
}

pub(crate) fn orphan_bytes(
    dir: &Path,
    referenced: &HashSet<String>,
    remove: bool,
) -> io::Result<u64> {
    let names = referenced.iter().map(String::as_str).collect();
    let owners = referenced
        .iter()
        .filter_map(|r| Some((stem_of(r)?, Vec::new())))
        .collect();
    let action = if remove {
        Action::Smart
    } else {
        Action::Measure
    };
    let summary = scan(dir, &names, &owners, None, action)?;
    Ok(if remove {
        summary.freed
    } else {
        summary.reclaimable
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hitode-covers-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // spec: HOST-VNDB-1
    #[test]
    fn stores_migrates_serves_and_prunes_cover_files() {
        let dir = temp_dir("lifecycle");
        let name = store(&dir, "v17", "image/png", b"png-bytes").unwrap();
        assert!(valid_name(&name));
        assert!(name.starts_with("v17-"));
        assert!(name.ends_with(".png"));

        let url = url_for(&name);
        assert!(url.ends_with(&format!("/{name}")));
        assert_eq!(normalize_stored(&url), name);

        let (mime, bytes) = read_for_protocol(&dir, &format!("/{name}")).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"png-bytes");

        // Reject traversal and invalid names.
        assert!(read_for_protocol(&dir, "../library.json").is_none());
        assert!(read_for_protocol(&dir, "sub/v17.png").is_none());
        assert!(read_for_protocol(&dir, "v17.svg").is_none());

        // Migrate legacy inline Base64 data URI.
        let migrated = migrate_data_uri(&dir, "v42", "data:image/jpeg;base64,/9j/4AAQ").unwrap();
        assert!(migrated.starts_with("v42-"));
        assert!(migrated.ends_with(".jpg"));
        assert!(directory(&dir).join(&migrated).is_file());

        // Pruning keeps referenced covers and drops orphans and temp files.
        fs::write(directory(&dir).join(".leftover.tmp"), b"tmp").unwrap();
        let keep = HashSet::from([name.clone()]);
        assert_eq!(orphan_bytes(&dir, &keep, false).unwrap(), 9);
        prune_orphans(&dir, &keep).unwrap();
        assert_eq!(orphan_bytes(&dir, &keep, false).unwrap(), 0);
        assert!(directory(&dir).join(&name).is_file());
        assert!(!directory(&dir).join(&migrated).exists());
        assert!(!directory(&dir).join(".leftover.tmp").exists());

        #[cfg(unix)]
        {
            let outside = dir.join("secret.png");
            fs::write(&outside, b"secret").unwrap();
            std::os::unix::fs::symlink(&outside, directory(&dir).join("v99-0000000000000000.png"))
                .unwrap();
            assert!(read_for_protocol(&dir, "v99-0000000000000000.png").is_none());
        }

        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-13
    #[test]
    fn smart_cover_cleanup_accounts_for_shared_overrides_thresholds_and_orphans() {
        let dir = temp_dir("smart");
        let root = directory(&dir);
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 85)
            .encode(&vec![0; 720 * 720], 720, 720, jpeg_encoder::ColorType::Luma)
            .unwrap();
        let shared = store(&dir, "shared", "image/jpeg", &bytes).unwrap();
        let large = store(&dir, "large", "image/jpeg", &bytes).unwrap();
        let off = store(&dir, "off", "image/jpeg", &bytes).unwrap();
        let owners = [
            ("a", shared.clone()),
            ("archived", shared.clone()),
            ("b", large.clone()),
            ("c", off.clone()),
        ];
        let policy: Policy = serde_json::from_value(serde_json::json!({
            "default": {"filter":"cunny","threshold":"720p"},
            "overrides": {"archived":{"filter":"cunny","threshold":"all"},"c": null}
        }))
        .unwrap();
        let run = |action| storage(&dir, owners.iter().cloned(), &policy, action).unwrap();
        for filter in ["anime4k", "cunny"] {
            fs::create_dir_all(root.join(UPSCALED_DIR).join(filter)).unwrap();
            for name in [&shared, &large, &off] {
                fs::write(upscaled_path(&dir, filter, name).unwrap(), b"cache").unwrap();
            }
        }
        fs::write(root.join("orphan.jpg"), b"old").unwrap();
        fs::write(root.join("interrupted.tmp"), b"t").unwrap();
        fs::write(root.join("upscaled/cunny/orphan.jpg"), b"cache").unwrap();
        let before = run(Action::Measure);
        assert_eq!(before.original_bytes, 3 * bytes.len() as u64);
        assert_eq!(before.unused_bytes, 4);
        assert_eq!(before.filters["cunny"], 20);
        assert_eq!(before.reclaimable, 34);
        let after = run(Action::Smart);
        assert_eq!(after.freed, before.reclaimable);
        assert_eq!(after.filters["cunny"], 5);
        assert_eq!(after.removed.len(), 6);
        assert!(upscaled_path(&dir, "cunny", &shared).unwrap().exists());
        assert_eq!(run(Action::Smart).freed, 0);
        assert_eq!(run(Action::Measure).original_bytes, before.original_bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-13
    #[test]
    fn cover_cleanup_scopes_only_remove_selected_derivatives() {
        let dir = temp_dir("scopes");
        let root = directory(&dir);
        let owners = [
            ("a", "shared.png"),
            ("b", "shared.png"),
            ("a", "banner.png"),
            ("b", "other.png"),
        ];
        let policy = Policy::default();
        let run = |action| {
            storage(
                &dir,
                owners.iter().map(|&(id, name)| (id, name.to_owned())),
                &policy,
                action,
            )
            .unwrap()
        };
        fs::create_dir_all(&root).unwrap();
        for (_, name) in owners {
            fs::write(root.join(name), b"original").unwrap();
            for filter in ["anime4k", "artcnn"] {
                let path =
                    upscaled_path(&dir, filter, &upscaled_cache_name(name).unwrap()).unwrap();
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"abc").unwrap();
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("upscaled/k7")).unwrap();
        let game = |remove| Action::Game {
            id: "a".into(),
            remove,
        };
        assert_eq!(run(game(false)).filters.values().sum::<u64>(), 6);
        let single = run(game(true));
        assert_eq!(single.freed, 6);
        assert!(single.removed.contains(&"artcnn/banner".to_owned()));
        assert_eq!(run(game(true)).freed, 0);
        let filter = run(Action::Filter("artcnn".into()));
        assert_eq!(filter.freed, 6);
        assert_eq!(filter.filters["anime4k"], 6);
        assert!(root.join("upscaled/anime4k/shared.jpg").is_file());
        assert_eq!(run(Action::All).freed, 6);
        assert_eq!(run(Action::All).freed, 0);
        assert_eq!(run(Action::Measure).original_bytes, 24);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn serves_and_prunes_upscaled_cover_cache() {
        let dir = temp_dir("upscaled");
        let name = store(&dir, "v17", "image/png", b"png-bytes").unwrap();
        let cache_name = upscaled_cache_name(&name).unwrap();
        let cached = upscaled_path(&dir, "artcnn", &cache_name).unwrap();
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"upscaled-jpg").unwrap();

        let url = upscaled_url_for("artcnn", &cache_name).unwrap();
        assert!(url.ends_with(&format!("/upscaled/artcnn/{cache_name}")));
        let (mime, bytes) =
            read_for_protocol(&dir, &format!("/upscaled/artcnn/{cache_name}")).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(bytes, b"upscaled-jpg");

        // Reject unknown filters and traversal attempts.
        assert!(read_for_protocol(&dir, &format!("/upscaled/bogus/{cache_name}")).is_none());
        assert!(read_for_protocol(&dir, "/upscaled/artcnn/../v17.jpg").is_none());
        assert!(read_for_protocol(&dir, "/upscaled/../library.json").is_none());

        // Referenced originals keep their upscaled copies; unreferenced ones are pruned.
        let keep = HashSet::from([name.clone()]);
        assert_eq!(orphan_bytes(&dir, &keep, false).unwrap(), 0);
        assert_eq!(
            orphan_bytes(&dir, &HashSet::new(), false).unwrap(),
            (b"png-bytes".len() + b"upscaled-jpg".len()) as u64
        );
        prune_orphans(&dir, &HashSet::new()).unwrap();
        assert!(!cached.exists());

        fs::remove_dir_all(dir).unwrap();
    }
}
