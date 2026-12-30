//! Repository handoff uses the bundle codec, but never a URL or webview payload.
use super::*;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudOfferSummary {
    kind: String,
    label: String,
    endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bucket_or_share: Option<String>,
    encrypted: bool,
    #[serde(default)]
    already_configured: bool,
    // An opaque identity for comparing accounts without revealing usernames.
    identity: String,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudOfferImportOutcome {
    pub(crate) imported_count: usize,
    pub(crate) updated_count: usize,
    pub(crate) skipped_count: usize,
}

fn summary(backend: &CloudBackendConfig, encrypted: bool) -> Result<CloudOfferSummary, String> {
    let origin = |s: &str| validate_endpoint_url(s, true).map(|u| u.origin().ascii_serialization());
    let (kind, label, endpoint) = match backend {
        CloudBackendConfig::WebDav { url, .. } => ("webDav", "WebDAV", origin(url)?),
        CloudBackendConfig::S3 { endpoint, .. } => ("s3", "S3", origin(endpoint)?),
        CloudBackendConfig::Smb { server, .. } => ("smb", "SMB", server.clone()),
        _ => return Err("Unsupported repository".into()),
    };
    Ok(CloudOfferSummary {
        kind: kind.into(),
        label: label.into(),
        endpoint,
        bucket_or_share: match backend {
            CloudBackendConfig::S3 { bucket, .. } => Some(bucket.clone()),
            CloudBackendConfig::Smb { share, .. } => Some(share.clone()),
            _ => None,
        },
        encrypted,
        already_configured: false,
        identity: backend_identity_tag(backend).ok_or("Invalid repository")?,
    })
}

fn slots(data: &Path) -> Result<Vec<PathBuf>, String> {
    profiles::recover(data)?;
    let mut dirs = vec![data.to_owned()];
    dirs.extend(profiles::directories(data)?);
    Ok(dirs)
}

pub(crate) fn mark_configured(data: &Path, rows: &mut [CloudOfferSummary]) -> Result<(), String> {
    let _guard = lock_cloud_state();
    let dirs = slots(data)?;
    for row in rows {
        row.already_configured = dirs.iter().any(|dir| {
            backend_identity_tag(&read_config(dir).backend).as_ref() == Some(&row.identity)
        });
    }
    Ok(())
}

pub(crate) type Payload = (Vec<CloudOfferSummary>, Zeroizing<Vec<u8>>);
pub(crate) fn prepare(data: &Path, mut ids: Vec<Option<String>>) -> Result<Payload, String> {
    let _guard = lock_cloud_state();
    profiles::recover(data)?;
    if ids.is_empty() {
        ids.push(None);
        ids.extend(profiles::members(data)?.into_iter().map(Some));
    }
    if ids.len() > 8 {
        return Err("Too many repositories".into());
    }
    let mut rows = Vec::new();
    let mut bundles = Vec::new();
    for id in ids {
        let cfg = read_config(&profiles::selected(data, id.as_deref())?);
        if !cfg.enabled || !portable_backend(&cfg.backend) {
            continue;
        }
        let bundle = selected_bundle(data, id.as_deref())?;
        let (backend, _, _) = validate_bundle(&bundle)?;
        let row = summary(&backend, bundle.encrypt)?;
        if rows.contains(&row) {
            return Err("Duplicate repository".into());
        }
        rows.push(row);
        bundles.push(bundle);
    }
    if rows.is_empty() {
        return Err("No portable repositories".into());
    }
    let bytes = Zeroizing::new(serde_json::to_vec(&bundles).map_err(|_| "Cannot encode offer")?);
    if bytes.len() > 128 * 1024 {
        return Err("Offer too large".into());
    }
    Ok((rows, bytes))
}

pub(crate) fn accept(
    data: &Path,
    bytes: &[u8],
    expected: &[CloudOfferSummary],
    replace: bool,
) -> Result<CloudOfferImportOutcome, String> {
    if bytes.len() > 128 * 1024 {
        return Err("Offer too large".into());
    }
    let bundles: Vec<CloudConfigBundle> =
        serde_json::from_slice(bytes).map_err(|_| "Invalid offer")?;
    if !(1..=8).contains(&bundles.len()) || bundles.len() != expected.len() {
        return Err("Invalid offer".into());
    }
    let mut validated = Vec::new();
    for (bundle, row) in bundles.iter().zip(expected) {
        let (backend, secrets, pin) =
            validate_bundle(bundle).map_err(|_| "Invalid repository settings")?;
        let mut actual = summary(&backend, bundle.encrypt)?;
        // Earlier peers send only the origin and the same full identity tag.
        if row.bucket_or_share.is_none() {
            actual.bucket_or_share = None;
        }
        if actual != *row || pin != bundle.known_repo_id {
            return Err("Offer changed".into());
        }
        validated.push((backend, secrets, pin, bundle.encrypt));
    }
    let _guard = lock_cloud_state();
    let mut dirs = slots(data)?;
    let mut ids = profiles::members(data)?;
    let mut result = CloudOfferImportOutcome::default();
    for (i, (backend, secrets, pin, encrypt)) in validated.into_iter().enumerate() {
        let primary = read_config(data);
        let existing = dirs
            .iter()
            .position(|d| backend_identity_matches(&read_config(d).backend, &backend));
        let primary_target = !primary.enabled || (replace && i == 0);
        let target = if primary_target { Some(0) } else { existing };
        let mut new_id = None;
        let dir = if let Some(slot) = target {
            dirs[slot].clone()
        } else {
            if dirs.len() >= 8 {
                result.skipped_count += 1;
                continue;
            }
            let id = new_random_id("slot");
            let dir = profiles::base(data).join(&id);
            new_id = Some(id);
            dir
        };
        let previous = read_config(&dir);
        load_cloud_secrets_unlocked(&dir)?;
        let cfg = CloudConfig {
            version: CLOUD_CONFIG_VERSION,
            enabled: true,
            backend,
            encrypt,
            known_repo_id: pin,
            paused: existing.is_some() && previous.paused,
            auto_sync_on_launch: primary.auto_sync_on_launch,
            auto_sync_on_exit: primary.auto_sync_on_exit,
            last_synced_at: None,
        };
        CLOUD_SECRETS
            .save_protected(&cloud_secrets_path(&dir), &secrets)
            .map_err(|_| "Device storage unavailable")?;
        write_json_atomic(&cloud_config_path(&dir), &cfg).map_err(|_| "Cannot save repository")?;
        if let Some(id) = new_id {
            ids.push(id);
            write_json_atomic(&profiles::index(data), &ids)
                .map_err(|_| "Cannot save repositories")?;
            dirs.push(dir);
        } else if primary_target && existing != Some(0) {
            if let Some(slot) = existing {
                // Retire the duplicate only after the protected primary is durable.
                ids.remove(slot - 1);
                write_json_atomic(&profiles::index(data), &ids)
                    .map_err(|_| "Cannot save repositories")?;
                profiles::forget(&dirs.remove(slot))?;
            }
            prune_pending_for_other_destinations_unlocked(
                data,
                backend_identity_tag(&cfg.backend).as_deref(),
            );
        }
        if existing.is_some() {
            result.updated_count += 1
        } else {
            result.imported_count += 1
        }
    }
    Ok(result)
}
