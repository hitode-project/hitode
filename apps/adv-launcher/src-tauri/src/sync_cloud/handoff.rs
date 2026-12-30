//! Repository handoff uses the bundle codec, but never a URL or webview payload.
use super::*;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudOfferSummary {
    pub(crate) kind: String,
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
        CloudBackendConfig::Hub { peer } => ("hub", "Hitode", peer.clone()),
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
pub(crate) fn prepare(
    data: &Path,
    mut ids: Vec<Option<String>>,
    sender: &str,
    include_hub: bool,
) -> Result<Payload, String> {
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
        let local = matches!(&cfg.backend, CloudBackendConfig::Hub { peer } if peer.is_empty());
        if !cfg.enabled || !(portable_backend(&cfg.backend) || include_hub && local) {
            continue;
        }
        let bundle = selected_bundle(data, id.as_deref(), Some(sender))?;
        let (backend, _, _) = validate_bundle(&bundle, Some(sender))?;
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

// The configuration replacement commits a slot. Until then the previous
// credentials must remain recoverable, including across a process exit.
const BACKUP: CredentialStore = CredentialStore("cloud-handoff");

pub(super) fn journal(data: &Path) -> PathBuf {
    profiles::base(data).join("handoff.json")
}

#[derive(Serialize, Deserialize)]
struct Replacement {
    slot: Option<String>,
    previous: Option<CloudSecrets>,
    next: CloudConfig,
    retire: Option<String>,
}

impl Replacement {
    fn directory(&self, data: &Path) -> Result<PathBuf, String> {
        match &self.slot {
            None => Ok(data.to_owned()),
            Some(id) if profiles::valid_slot(id) => Ok(profiles::base(data).join(id)),
            _ => Err("Invalid repository slot".into()),
        }
    }

    fn rollback(&self, data: &Path) -> Result<(), String> {
        let path = cloud_secrets_path(&self.directory(data)?);
        if let Some(old) = &self.previous {
            CLOUD_SECRETS
                .save_protected(&path, old)
                .map_err(|_| "Cannot restore repository credentials")?;
        } else if let Err(e) = fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err("Cannot remove repository credentials".into());
        }
        clear_journal(data)
    }

    fn finish(&self, data: &Path) -> Result<(), String> {
        if let Some(id) = &self.retire {
            if !profiles::valid_slot(id) || self.slot.is_some() {
                return Err("Invalid repository retirement".into());
            }
            let mut ids = profiles::members(data)?;
            if ids.contains(id) {
                ids.retain(|member| member != id);
                write_json_atomic(&profiles::index(data), &ids)
                    .map_err(|_| "Cannot save repositories")?;
            }
            profiles::forget(&profiles::base(data).join(id))?;
        }
        clear_journal(data)
    }
}

fn clear_journal(data: &Path) -> Result<(), String> {
    fs::remove_file(journal(data)).map_err(|_| "Cannot finish repository update".into())
}

pub(super) fn recover(data: &Path) -> Result<(), String> {
    let Some(change) = BACKUP
        .read_protected::<Replacement>(&journal(data))
        .map_err(|_| "Cannot recover repository update")?
    else {
        return Ok(());
    };
    let path = cloud_config_path(&change.directory(data)?);
    let committed = match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice::<CloudConfig>(&bytes)
                .map_err(|_| "Cannot read repository settings")?
                == change.next
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return Err("Cannot read repository settings".into()),
    };
    if committed {
        change.finish(data)
    } else {
        change.rollback(data)
    }
}

fn replace_slot(data: &Path, change: &Replacement, secrets: &CloudSecrets) -> Result<(), String> {
    let dir = change.directory(data)?;
    BACKUP
        .save_protected(&journal(data), change)
        .map_err(|_| "Cannot back up repository")?;
    if CLOUD_SECRETS
        .save_protected(&cloud_secrets_path(&dir), secrets)
        .is_err()
    {
        clear_journal(data)?;
        return Err("Device storage unavailable".into());
    }
    if write_json_atomic(&cloud_config_path(&dir), &change.next).is_err() {
        change.rollback(data)?;
        return Err("Cannot save repository".into());
    }
    change.finish(data)
}

pub(crate) fn accept(
    data: &Path,
    bytes: &[u8],
    expected: &[CloudOfferSummary],
    replace: bool,
    sender: &str,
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
            validate_bundle(bundle, Some(sender)).map_err(|_| "Invalid repository settings")?;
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
        let (old, protection) = load_cloud_secrets_unlocked(&dir)?;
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
        if let Some(id) = new_id {
            // A new slot stays invisible until membership is published.
            ids.push(id);
            let publish = || -> Result<(), String> {
                CLOUD_SECRETS
                    .save_protected(&cloud_secrets_path(&dir), &secrets)
                    .map_err(|_| "Device storage unavailable")?;
                write_json_atomic(&cloud_config_path(&dir), &cfg)
                    .map_err(|_| "Cannot save repository")?;
                write_json_atomic(&profiles::index(data), &ids)
                    .map_err(|_| "Cannot save repositories".into())
            };
            if let Err(e) = publish() {
                profiles::forget(&dir)?;
                return Err(e);
            }
            dirs.push(dir);
        } else {
            let duplicate = existing.filter(|&slot| primary_target && slot != 0);
            let change = Replacement {
                slot: target
                    .filter(|&slot| slot != 0)
                    .map(|slot| ids[slot - 1].clone()),
                previous: (protection != Protection::Empty).then_some(old),
                next: cfg,
                retire: duplicate.map(|slot| ids[slot - 1].clone()),
            };
            replace_slot(data, &change, &secrets)?;
            if let Some(slot) = duplicate {
                ids.remove(slot - 1);
                dirs.remove(slot);
            }
            if primary_target && existing != Some(0) {
                prune_pending_for_other_destinations_unlocked(
                    data,
                    backend_identity_tag(&change.next.backend).as_deref(),
                );
            }
        }
        if existing.is_some() {
            result.updated_count += 1
        } else {
            result.imported_count += 1
        }
    }
    Ok(result)
}

// spec: HOST-SAVE-9 HOST-SAVE-10 HOST-SAVE-22
#[test]
fn handoff_restores_credentials_and_replays_duplicate_retirement() {
    let data = std::env::temp_dir().join(new_random_id("handoff"));
    let config = cloud_config_path(&data);
    let path = cloud_secrets_path(&data);
    let secrets = |value: &str| CloudSecrets {
        backend_id: None,
        webdav_password: None,
        s3_secret_access_key: None,
        passphrase: Some(value.into()),
    };
    let previous = secrets("previous");
    let incoming = secrets("incoming");
    CLOUD_SECRETS.save_protected(&path, &previous).unwrap();
    let id = "slot_second";
    let extra = profiles::base(&data).join(id);
    let change = Replacement {
        slot: None,
        previous: Some(previous),
        next: CloudConfig {
            enabled: true,
            backend: CloudBackendConfig::WebDav {
                url: "https://example.org/saves".into(),
                username: "fixture".into(),
                allow_insecure_http: false,
            },
            ..Default::default()
        },
        retire: Some(id.into()),
    };
    write_json_atomic(&profiles::index(&data), &[id]).unwrap();
    write_json_atomic(&cloud_config_path(&extra), &change.next).unwrap();
    CLOUD_SECRETS
        .save_protected(&cloud_secrets_path(&extra), &incoming)
        .unwrap();
    let passphrase = || {
        load_cloud_secrets_unlocked(&data)
            .unwrap()
            .0
            .passphrase
            .clone()
            .unwrap()
    };

    // A directory at the config file prevents atomic replacement.
    fs::create_dir(&config).unwrap();
    assert_eq!(
        replace_slot(&data, &change, &incoming).unwrap_err(),
        "Cannot save repository"
    );
    assert_eq!(passphrase(), "previous");
    assert!(!journal(&data).exists());
    fs::remove_dir(&config).unwrap();
    write_json_atomic(&config, &CloudConfig::default()).unwrap();

    // Restart on either side of the configuration commit.
    for committed in [false, true] {
        BACKUP.save_protected(&journal(&data), &change).unwrap();
        CLOUD_SECRETS.save_protected(&path, &incoming).unwrap();
        if committed {
            write_json_atomic(&config, &change.next).unwrap();
        }
        assert!(profiles::selected_readonly(&data, None).is_err());
        profiles::recover(&data).unwrap();
        profiles::recover(&data).unwrap();
        assert_eq!(
            passphrase(),
            if committed { "incoming" } else { "previous" }
        );
        assert_eq!(profiles::members(&data).unwrap().is_empty(), committed);
        assert_eq!(cloud_secrets_path(&extra).exists(), !committed);
        assert!(!journal(&data).exists());
    }
    fs::remove_dir_all(data).unwrap();
}
