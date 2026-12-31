//! Single-use transfers scoped to one authenticated pairing and one app data directory.
use super::*;
use crate::sync_cloud::handoff::{self, CloudOfferImportOutcome, CloudOfferSummary};
use std::sync::Condvar;
use tauri::{AppHandle, Manager};

const TTL: Duration = Duration::from_secs(180);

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
struct Received {
    preview: Preview,
    deadline: Instant,
}

#[derive(Default)]
struct Transfers {
    offers: BTreeMap<Key, Offer>,
    previews: BTreeMap<Key, Received>,
    watching: bool,
}
static TRANSFERS: LazyLock<Mutex<Transfers>> = LazyLock::new(Default::default);
static CHANGED: Condvar = Condvar::new();

impl Transfers {
    fn active_previews(&mut self) -> &mut BTreeMap<Key, Received> {
        let now = (Instant::now(), library::now());
        self.previews
            .retain(|_, p| p.deadline > now.0 && p.preview.expires_at > now.1);
        &mut self.previews
    }

    fn expire(&mut self) {
        let now = (Instant::now(), library::now());
        self.offers
            .retain(|_, o| o.deadline > now.0 && o.preview.expires_at > now.1);
        self.active_previews();
    }

    // Insertion and worker exit share the same lock, so neither can miss
    // the other. Wake for an earlier deadline or cancellation.
    fn watch(&mut self) -> bool {
        if self.watching {
            CHANGED.notify_one();
            return false;
        }
        self.watching = true;
        thread::spawn(|| {
            let mut transfers = TRANSFERS.lock().unwrap();
            loop {
                transfers.expire();
                let next = transfers
                    .offers
                    .values()
                    .map(|o| o.deadline)
                    .chain(transfers.previews.values().map(|p| p.deadline))
                    .min();
                let Some(deadline) = next else {
                    transfers.watching = false;
                    return;
                };
                let wait = deadline.saturating_duration_since(Instant::now());
                transfers = CHANGED.wait_timeout(transfers, wait).unwrap().0;
            }
        });
        true
    }
}

fn active() -> std::sync::MutexGuard<'static, Transfers> {
    let mut transfers = TRANSFERS.lock().unwrap();
    transfers.expire();
    transfers
}

fn remember(key: Key, preview: Preview) -> bool {
    let ttl = Duration::from_millis(preview.expires_at.saturating_sub(library::now())).min(TTL);
    let mut transfers = active();
    if ttl.is_zero() {
        transfers.previews.remove(&key);
        return false;
    }
    transfers.previews.insert(
        key,
        Received {
            preview,
            deadline: Instant::now() + ttl,
        },
    );
    transfers.watch();
    true
}

fn retrieve(
    key: &Key,
    rpc: impl FnOnce(&LanRequest) -> Result<(LanResponse, Vec<u8>), String>,
) -> Result<handoff::Payload, String> {
    let expected = active()
        .previews
        .get(key)
        .ok_or("Preview the offer first")?
        .preview
        .clone();
    // Do not hold the cache lock over the network or consume a preview on
    // transport failure. A concurrent refresh may already show another offer.
    let (response, bytes) = rpc(&LanRequest::TakeCloudOffer {
        id: expected.id.clone(),
    })?;
    let bytes = Zeroizing::new(bytes);
    let taken = matches!(response, LanResponse::CloudTaken);
    if taken || matches!(&response, LanResponse::Err { message } if message == "Offer unavailable")
    {
        let mut transfers = active();
        if transfers
            .previews
            .get(key)
            .is_some_and(|p| p.preview.id == expected.id)
        {
            transfers.previews.remove(key);
            CHANGED.notify_one();
        }
    }
    if !taken {
        return Err("Offer unavailable".into());
    }
    Ok((expected.repositories, bytes))
}

pub(super) fn get(data: &Path, peer: &str) -> Option<Preview> {
    active()
        .offers
        .get(&(data.into(), peer.into()))
        .map(|o| o.preview.clone())
}
pub(super) fn cancel(data: &Path, peer: Option<&str>) {
    active()
        .offers
        .retain(|(d, p), _| d != data || peer.is_some_and(|id| id != p));
    CHANGED.notify_one();
}
pub(super) fn take(data: &Path, peer: &str, id: &str) -> (LanResponse, Vec<u8>) {
    let mut transfers = active();
    let map = &mut transfers.offers;
    let key = (data.into(), peer.into());
    if map.get(&key).is_some_and(|o| o.preview.id == id) {
        let mut offer = map.remove(&key).unwrap();
        CHANGED.notify_one();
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
    include_hub: bool,
) -> Result<Outgoing, String> {
    let peer = paired(data, &peer_id)?;
    let sender = save_sync::load_or_create_device_identity(data).map_err(|e| e.to_string())?;
    let (repositories, bytes) = handoff::prepare(data, repo_ids, &sender.device_id, include_hub)?;
    let expires_at = library::now() + TTL.as_millis() as u64;
    let preview = Preview {
        id: crate::save_sets::new_random_id("offer"),
        expires_at,
        repositories: repositories.clone(),
    };
    let key = (data.to_owned(), peer_id.clone());
    let mut transfers = active();
    if !peer.keys_match(&paired(data, &peer_id)?) {
        return Err("Pairing changed".into());
    }
    if repositories.iter().any(|r| r.kind == "hub") {
        set_hub_access(data, &peer_id, true)?;
    }
    transfers.offers.insert(
        key,
        Offer {
            preview,
            deadline: Instant::now() + TTL,
            bytes,
        },
    );
    transfers.watch();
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
    include_hub: bool,
) -> Result<Outgoing, String> {
    let dir = data(&app)?;
    tauri::async_runtime::spawn_blocking(move || offer(&dir, peer_id, repo_ids, include_hub))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) fn save_sync_lan_cloud_offer_status(app: AppHandle) -> Result<Vec<Outgoing>, String> {
    let dir = data(&app)?;
    Ok(active()
        .offers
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
        if !remember((dir, peer_id.clone()), preview) {
            return Ok(None);
        }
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
        let (repositories, bytes) =
            retrieve(&(dir.clone(), peer_id.clone()), |req| t.rpc(req, &[]))?;
        handoff::accept(&dir, &bytes, &repositories, replace_primary, &peer_id)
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
        active().previews.remove(&(dir, peer_id));
        CHANGED.notify_one();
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
        .offers
        .get_mut(&(data.into(), id.into()))
        .unwrap()
        .deadline = Instant::now();
}

#[cfg(test)]
fn fixture(id: &str) -> Preview {
    Preview {
        id: id.into(),
        repositories: vec![],
        expires_at: library::now() + 60_000,
    }
}

// spec: HOST-SAVE-9
#[test]
fn preview_survives_transport_failure_but_not_retrieval() {
    let key = (PathBuf::from("retry"), "peer".into());
    assert!(remember(key.clone(), fixture("first")));
    assert!(retrieve(&key, |_| Err("offline".into())).is_err());
    let (_, bytes) = retrieve(&key, |req| {
        assert!(matches!(req, LanRequest::TakeCloudOffer { id } if id == "first"));
        Ok((LanResponse::CloudTaken, vec![1]))
    })
    .unwrap();
    assert_eq!(*bytes, [1]);
    assert!(!active().previews.contains_key(&key));
    assert!(remember(key.clone(), fixture("second")));
    retrieve(&key, |_| {
        assert!(remember(key.clone(), fixture("third")));
        Ok((LanResponse::CloudTaken, vec![]))
    })
    .unwrap();
    assert_eq!(active().previews[&key].preview.id, "third");
    assert!(
        retrieve(&key, |_| Ok((
            LanResponse::Err {
                message: "Offer unavailable".into()
            },
            vec![]
        )))
        .is_err()
    );
    assert!(!active().previews.contains_key(&key));
}

// spec: HOST-SAVE-9
#[test]
fn one_watchdog_expires_abandoned_previews() {
    let key = (PathBuf::from("expiry"), "peer".into());
    assert!(remember(key.clone(), fixture("active")));
    {
        let mut transfers = active();
        for _ in 0..100 {
            assert!(!transfers.watch());
        }
        transfers.previews.get_mut(&key).unwrap().preview.expires_at = 0;
        assert!(!transfers.active_previews().contains_key(&key));
    }
    assert!(remember(key.clone(), fixture("abandoned")));
    TRANSFERS
        .lock()
        .unwrap()
        .previews
        .get_mut(&key)
        .unwrap()
        .deadline = Instant::now();
    CHANGED.notify_one();
    // Inspect the raw map without triggering expiry on access.
    let limit = Instant::now() + Duration::from_secs(3);
    while TRANSFERS.lock().unwrap().previews.contains_key(&key) {
        assert!(Instant::now() < limit);
        thread::sleep(Duration::from_millis(5));
    }
}
