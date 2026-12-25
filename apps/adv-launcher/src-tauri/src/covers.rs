//! Local cover image storage outside `library.json`.
//!
//! Covers are stored as raw binary image files under `<app_data_dir>/covers/`
//! and served to the webview through the custom `cover` URI scheme, avoiding
//! Base64 inflation and repeated full-image rewrites in `library.json`.
use base64::Engine;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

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

fn extension_for_mime(mime: &str) -> Option<&'static str> {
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

/// Removes unreferenced cover files and leftover temp files without following symlinks.
pub(crate) fn prune_orphans(app_data_dir: &Path, referenced: &HashSet<String>) -> io::Result<()> {
    orphan_bytes(app_data_dir, referenced, true).map(|_| ())
}

pub(crate) fn orphan_bytes(
    app_data_dir: &Path,
    referenced: &HashSet<String>,
    remove: bool,
) -> io::Result<u64> {
    let mut total = 0u64;
    let dir = directory(app_data_dir);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() || !kind.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !referenced.contains(name) && (valid_name(name) || name.ends_with(".tmp")) {
            total = total.saturating_add(entry.metadata()?.len());
            if remove {
                fs::remove_file(entry.path())?;
            }
        }
    }
    let referenced_stems: HashSet<&str> = referenced.iter().filter_map(|r| stem_of(r)).collect();
    let upscaled_root = dir.join(UPSCALED_DIR);
    if fs::symlink_metadata(&upscaled_root).is_ok_and(|meta| meta.is_dir()) {
        for &filter in UPSCALED_FILTERS {
            let filter_dir = upscaled_root.join(filter);
            if !fs::symlink_metadata(&filter_dir).is_ok_and(|meta| meta.is_dir()) {
                continue;
            }
            for entry in fs::read_dir(&filter_dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() || !kind.is_file() {
                    continue;
                }
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let orphaned = name.ends_with(".tmp")
                    || stem_of(name).is_some_and(|stem| !referenced_stems.contains(stem));
                if orphaned {
                    total = total.saturating_add(entry.metadata()?.len());
                    if remove {
                        fs::remove_file(entry.path())?;
                    }
                }
            }
        }
    }
    Ok(total)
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
