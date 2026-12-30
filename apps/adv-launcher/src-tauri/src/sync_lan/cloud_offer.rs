//! Single-use transfers scoped to one authenticated pairing and one app data directory.
use super::*;
use crate::sync_cloud::handoff::{self, CloudOfferImportOutcome, CloudOfferSummary};
use tauri::{AppHandle, Manager};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Preview {
    pub(super) id: String,
    expires_at: u64,
    pub(super) repositories: Vec<CloudOfferSummary>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Outgoing {
    peer_id: String,
    expires_at: u64,
    repositories: Vec<CloudOfferSummary>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncomingCloudOfferView {
    sender_device_id: String,
    sender_device_name: String,
    sender_fingerprint: String,
    expires_at: u64,
    repositories: Vec<CloudOfferSummary>,
}

struct Offer {
    preview: Preview,
    deadline: Instant,
    bytes: Zeroizing<Vec<u8>>,
}
type Key = (PathBuf, String);
static OFFERS: LazyLock<Mutex<BTreeMap<Key, Offer>>> = LazyLock::new(Default::default);
static PREVIEWS: LazyLock<Mutex<BTreeMap<Key, Preview>>> = LazyLock::new(Default::default);

fn active() -> std::sync::MutexGuard<'static, BTreeMap<Key, Offer>> {
    let mut map = OFFERS.lock().unwrap();
    map.retain(|_, o| o.deadline > Instant::now() && o.preview.expires_at > library::now());
    map
}
pub(super) fn get(data: &Path, peer: &str) -> Option<Preview> {
    active()
        .get(&(data.into(), peer.into()))
        .map(|o| o.preview.clone())
}
pub(super) fn cancel(data: &Path, peer: Option<&str>) {
    active().retain(|(d, p), _| d != data || peer.is_some_and(|id| id != p));
}
pub(super) fn take(data: &Path, peer: &str, id: &str) -> (LanResponse, Vec<u8>) {
    let mut map = active();
    let key = (data.into(), peer.into());
    if map.get(&key).is_some_and(|o| o.preview.id == id) {
        let mut offer = map.remove(&key).unwrap();
        (LanResponse::CloudTaken, std::mem::take(&mut *offer.bytes))
    } else {
        (
            LanResponse::Err {
                message: "Offer unavailable".into(),
            },
            vec![],
        )
    }
}

fn paired(data: &Path, id: &str) -> Result<TrustedPeer, String> {
    let cfg = load_lan_config(data)?;
    cfg.peers
        .into_iter()
        .find(|p| cfg.enabled && p.device_id == id)
        .ok_or("network_denied".into())
}
pub(super) fn offer(
    data: &Path,
    peer_id: String,
    repo_ids: Vec<Option<String>>,
) -> Result<Outgoing, String> {
    let peer = paired(data, &peer_id)?;
    let (repositories, bytes) = handoff::prepare(data, repo_ids)?;
    let expires_at = library::now() + 180_000;
    let preview = Preview {
        id: crate::save_sets::new_random_id("offer"),
        expires_at,
        repositories: repositories.clone(),
    };
    let key = (data.to_owned(), peer_id.clone());
    let ttl = Duration::from_secs(180);
    let mut map = active();
    if !peer.keys_match(&paired(data, &peer_id)?) {
        return Err("Pairing changed".into());
    }
    map.insert(
        key,
        Offer {
            preview,
            deadline: Instant::now() + ttl,
            bytes,
        },
    );
    drop(map);
    // Expire and wipe unattended offers even when neither device polls again.
    thread::spawn(move || {
        thread::sleep(ttl);
        drop(active());
    });
    Ok(Outgoing {
        peer_id,
        expires_at,
        repositories,
    })
}

fn connect(data: &Path, peer: &str) -> Result<LanPeerTransport, String> {
    LanPeerTransport::for_service(data, peer, |r| {
        matches!(
            r,
            LanResponse::Devices {
                cloud_offer: Some(true),
                ..
            }
        )
    })
}
fn data(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_data_dir().map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn save_sync_lan_offer_cloud_keys(
    app: AppHandle,
    peer_id: String,
    repo_ids: Vec<Option<String>>,
) -> Result<Outgoing, String> {
    let dir = data(&app)?;
    tauri::async_runtime::spawn_blocking(move || offer(&dir, peer_id, repo_ids))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) fn save_sync_lan_cloud_offer_status(app: AppHandle) -> Result<Vec<Outgoing>, String> {
    let dir = data(&app)?;
    Ok(active()
        .iter()
        .filter(|((d, _), _)| d == &dir)
        .map(|((_, p), o)| Outgoing {
            peer_id: p.clone(),
            expires_at: o.preview.expires_at,
            repositories: o.preview.repositories.clone(),
        })
        .collect())
}
#[tauri::command]
pub(crate) fn save_sync_lan_cancel_cloud_offer(
    app: AppHandle,
    peer_id: Option<String>,
) -> Result<(), String> {
    cancel(&data(&app)?, peer_id.as_deref());
    Ok(())
}

#[tauri::command]
pub(crate) async fn save_sync_lan_preview_cloud_offer(
    app: AppHandle,
    peer_id: String,
) -> Result<Option<IncomingCloudOfferView>, String> {
    let dir = data(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let peer = paired(&dir, &peer_id)?;
        let t = match connect(&dir, &peer_id) {
            Err(e) if e == "network_unsupported" => return Ok(None),
            r => r?,
        };
        let (
            LanResponse::CloudPreview {
                offer: Some(preview),
            },
            _,
        ) = t.rpc(&LanRequest::PreviewCloudOffer, &[])?
        else {
            return Ok(None);
        };
        let mut repositories = preview.repositories.clone();
        handoff::mark_configured(&dir, &mut repositories)?;
        let expires_at = preview.expires_at;
        PREVIEWS
            .lock()
            .unwrap()
            .insert((dir, peer_id.clone()), preview);
        Ok(Some(IncomingCloudOfferView {
            sender_device_id: peer_id,
            sender_device_name: peer.device_name,
            sender_fingerprint: peer.fingerprint,
            expires_at,
            repositories,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn save_sync_lan_accept_cloud_offer(
    app: AppHandle,
    peer_id: String,
    replace_primary: bool,
) -> Result<CloudOfferImportOutcome, String> {
    let dir = data(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let t = connect(&dir, &peer_id)?;
        let expected = PREVIEWS
            .lock()
            .unwrap()
            .remove(&(dir.clone(), peer_id))
            .ok_or("Preview the offer first")?;
        let (response, bytes) = t.rpc(&LanRequest::TakeCloudOffer { id: expected.id }, &[])?;
        let bytes = Zeroizing::new(bytes);
        if !matches!(response, LanResponse::CloudTaken) {
            return Err("Offer unavailable".into());
        }
        handoff::accept(&dir, &bytes, &expected.repositories, replace_primary)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) async fn save_sync_lan_decline_cloud_offer(
    app: AppHandle,
    peer_id: String,
) -> Result<(), String> {
    let dir = data(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let t = connect(&dir, &peer_id)?;
        PREVIEWS.lock().unwrap().remove(&(dir, peer_id));
        match t.rpc(&LanRequest::DeclineCloudOffer, &[])?.0 {
            LanResponse::CloudDeclined => Ok(()),
            _ => Err("Offer unavailable".into()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
pub(super) fn expire(data: &Path, id: &str) {
    active()
        .get_mut(&(data.into(), id.into()))
        .unwrap()
        .deadline = Instant::now();
}
